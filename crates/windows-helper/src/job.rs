//! Job objects: ending a command's whole tree, and finding what it listens on.
use std::io::{Error, Result};
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, OpenJobObjectW, QueryInformationJobObject,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
};

/// `JOB_OBJECT_QUERY`, which windows-sys keeps in another module's constants.
const QUERY: u32 = 0x0004;
/// `JOB_OBJECT_TERMINATE`.
const TERMINATE: u32 = 0x0008;

fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain([0]).collect()
}

fn check(ok: i32) -> Result<()> {
    if ok == 0 {
        Err(Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Puts this process in a job that Windows kills when its last handle closes.
/// The handle is left open on purpose, so that is when this process ends.
pub fn own_everything(name: &str) -> Result<()> {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated and outlives the call; `limits` is the
    // struct this information class expects, with its true size.
    unsafe {
        let job = CreateJobObjectW(null(), name.as_ptr());
        if job.is_null() {
            return Err(Error::last_os_error());
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ))?;
        check(AssignProcessToJobObject(job, GetCurrentProcess()))
    }
}

/// The TCP ports each job's processes listen on; empty for a job that is gone.
pub fn listening(jobs: &[String]) -> Result<Vec<Vec<u16>>> {
    let open = listeners()?;
    Ok(jobs
        .iter()
        .map(|job| {
            let pids = processes(job);
            let mut ports: Vec<u16> = open
                .iter()
                .filter(|(_, pid)| pids.contains(pid))
                .map(|(port, _)| *port)
                .collect();
            ports.sort_unstable();
            ports.dedup();
            ports
        })
        .collect())
}

/// Read from the table rather than tried with a bind, which Windows can allow
/// on loopback while another process holds every interface.
pub fn port_taken(port: u16) -> Result<Vec<u16>> {
    let taken = listeners()?.iter().any(|(open, _)| *open == port);
    Ok(taken.then_some(port).into_iter().collect())
}

/// Every listening TCP port, with the process that has it.
fn listeners() -> Result<Vec<(u16, u32)>> {
    // Row layouts: MIB_TCPROW_OWNER_PID is 6 u32s with the port at 2 and the
    // pid at 5; MIB_TCP6ROW_OWNER_PID is 14 with the port at 5 and pid at 13.
    let mut open = rows(AF_INET.into(), 6, 2, 5)?;
    open.extend(rows(AF_INET6.into(), 14, 5, 13)?);
    Ok(open)
}

fn rows(family: u32, width: usize, port: usize, pid: usize) -> Result<Vec<(u16, u32)>> {
    let mut table: Vec<u32> = vec![0; 4096];
    loop {
        let mut bytes = (table.len() * 4) as u32;
        // SAFETY: the buffer is `bytes` long, and the call writes no further.
        let code = unsafe {
            GetExtendedTcpTable(
                table.as_mut_ptr().cast(),
                &raw mut bytes,
                0,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        match code {
            0 => break,
            ERROR_INSUFFICIENT_BUFFER => table.resize(bytes as usize / 4 + 256, 0),
            code => return Err(Error::from_raw_os_error(code as i32)),
        }
    }
    let count = table[0] as usize;
    Ok(table[1..]
        .chunks_exact(width)
        .take(count)
        // The port is in network byte order in the low half of its field.
        .map(|row| (u16::from_be(row[port] as u16), row[pid]))
        .collect())
}

/// Ends each job and waits, a few seconds at most, for its processes to exit.
/// Until they have, Windows will not delete the folder they are standing in,
/// and their ports are still taken. A job that is gone already is skipped.
pub fn end(jobs: &[String]) {
    let mut leaving = Vec::new();
    for name in jobs {
        let name = wide(name);
        // SAFETY: `name` is NUL-terminated and each handle is closed once.
        unsafe {
            let job = OpenJobObjectW(QUERY | TERMINATE, 0, name.as_ptr());
            if job.is_null() {
                continue;
            }
            // Opened before they are ended: afterwards a pid may be another's.
            for pid in members(job) {
                let process = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
                if !process.is_null() {
                    leaving.push(process);
                }
            }
            TerminateJobObject(job, 1);
            CloseHandle(job);
        }
    }
    let until = Instant::now() + Duration::from_secs(5);
    for process in leaving {
        let left = until.saturating_duration_since(Instant::now());
        // SAFETY: opened above, and closed once here.
        unsafe {
            WaitForSingleObject(process, left.as_millis() as u32);
            CloseHandle(process);
        }
    }
}

fn processes(name: &str) -> Vec<u32> {
    let name = wide(name);
    // SAFETY: `name` is NUL-terminated, and the handle is closed once.
    unsafe {
        let job = OpenJobObjectW(QUERY, 0, name.as_ptr());
        if job.is_null() {
            return vec![];
        }
        let pids = members(job);
        CloseHandle(job);
        pids
    }
}

/// The processes in an open job.
///
/// # Safety
/// `job` must be an open job handle with query access.
unsafe fn members(job: HANDLE) -> Vec<u32> {
    // JOBOBJECT_BASIC_PROCESS_ID_LIST: two u32 counts, then pointer-wide pids.
    let mut list = vec![0usize; 1024];
    let ok = QueryInformationJobObject(
        job,
        JobObjectBasicProcessIdList,
        list.as_mut_ptr().cast(),
        (list.len() * size_of::<usize>()) as u32,
        null_mut(),
    );
    if ok == 0 {
        return vec![];
    }
    let count = (list[0] >> 32) as u32 as usize;
    list[1..]
        .iter()
        .take(count)
        .map(|pid| *pid as u32)
        .collect()
}
