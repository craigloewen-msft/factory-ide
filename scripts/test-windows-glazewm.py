"""Opt-in WSL reproduction: python3 scripts/test-windows-glazewm.py /mnt/c/cDev/glazewm

Use a trusted GlazeWM checkout, Git for Windows, Windows tar.exe, and Windows
Rust with stable, the project's toolchain, and its locked dependencies cached.
The trial builds only a disposable archive of HEAD, never the user's working tree.
"""
from pathlib import Path
import runpy
import subprocess as sp
import sys
from tempfile import TemporaryDirectory


trial = runpy.run_path(str(Path(__file__).with_name('windows-trial.py')))


def request(worker, op):
    trial['send'](worker, op)
    response = trial['receive'](worker)
    assert response['op'] == op, response
    return response['result']


def check_build(helper, source):
    worker, root, _ = trial['launch'](helper, 'windows', project=True)
    with worker:
        checkout = Path(sp.check_output(['wslpath', '-u', root], text=True).strip())
        assert checkout.name == 'fixture' and not any(checkout.iterdir())
        git = ['git.exe', 'rev-parse', 'HEAD']
        env = trial['fixture_env']()
        revision = sp.check_output(git, cwd=source, env=env, text=True).strip()
        print('Testing GlazeWM', revision, flush=True)
        with TemporaryDirectory() as temp:
            archive = Path(temp) / 'source.tar'
            with archive.open('wb') as data:
                sp.run(['git.exe', 'archive', '--format=tar', revision], cwd=source,
                       env=env, stdout=data, check=True)
            with archive.open('rb') as data:
                sp.run(['tar.exe', '-xf', '-', '-C', root], stdin=data, check=True)
        head = request(worker, 'prepare')
        assert request(worker, 'head') == head
        assert request(worker, 'build') is True
        for name in ('glazewm.exe', 'glazewm-cli.exe'):
            artifact = checkout / 'target/windows/debug' / name
            assert artifact.is_file() and artifact.stat().st_size, f'Missing build output: {artifact}'
            print(name, artifact.stat().st_size, 'bytes', flush=True)
        assert request(worker, 'head') == head
        assert request(worker, 'git') == ''
    assert worker.returncode == 0 and not checkout.parent.exists()


if __name__ == '__main__':
    if not __debug__ or len(sys.argv) != 2:
        sys.exit(__doc__)
    temp = sp.check_output(['powershell.exe', '-NoProfile', '-NonInteractive', '-Command',
                            '[IO.Path]::GetTempPath()'], text=True).strip()
    base = sp.check_output(['wslpath', '-u', temp], text=True).strip()
    with TemporaryDirectory(dir=base) as target:
        windows_target = sp.check_output(['wslpath', '-w', target], text=True).strip()
        sp.run(['cargo.exe', '+stable', 'build', '--locked', '-p', 'native-ops',
                '--example', 'interop', '--target-dir', windows_target], check=True)
        check_build(Path(target) / 'debug/examples/interop.exe', Path(sys.argv[1]))
