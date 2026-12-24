//! Shared resources and the folders a plan may see.

use super::*;

/// Every shared resource this kingdom knows about, and what each is doing.
///
/// The whole ledger in one call, host scope and every city at once. See
/// [`crate::services::inventory`] for why it is not per city and why it costs
/// one Docker question rather than one per row.
///
/// The kingdom's lock is taken and **released** before the await: `inventory`
/// shells out to `docker`, and holding a `std::sync::Mutex` across an await
/// point is the deadlock `city_root_in` already warns about, with a subprocess
/// on top of it.
#[server(SharedResources, "/api")]
pub async fn shared_resources() -> Result<factory_core::ResourceInventory, ServerFnError> {
    let kingdom = { lock()?.clone() };
    Ok(crate::services::inventory(&kingdom).await)
}

/// The folders Kingdom offers to share with a sealed plan on this machine.
///
/// Answered per *city*, because the answer depends on what has already been
/// declared -- for the machine and for that project -- and an offer already
/// taken is shown as taken rather than repeated.
///
/// Read afresh on each asking rather than cached: the user may install a
/// toolchain while Kingdom runs, and one who just did should not have to
/// restart the server to be offered it.
#[server(MountOffers, "/api")]
pub async fn mount_offers(
    city: Option<String>,
) -> Result<Vec<factory_core::services::MountCandidate>, ServerFnError> {
    let city_root = {
        let kingdom = lock()?;
        city.map(factory_core::CityId::new)
            .and_then(|id| kingdom.city(&id).cloned())
            .map(|c| c.checkout(&kingdom.root))
    };
    Ok(crate::services::mount_candidates(city_root.as_deref()))
}

/// Shares a folder with sealed plans, by writing it to a manifest.
///
/// Takes the folders of **one offer** rather than a single path, because a
/// toolchain is usually more than one folder and half of one is a toolchain
/// that does not work -- `~/.cargo` without `~/.rustup` gives a `cargo` that
/// re-downloads the toolchain on every build.
///
/// # Why the city is a `CityId` and not a path
///
/// The same reason [`declare_shared_resource`] gives: the browser cannot be
/// trusted with a filesystem path, so a city id is resolved against the open
/// kingdom here.
#[server(DeclareMount, "/api")]
pub async fn declare_mount(
    scope: String,
    city: Option<String>,
    folders: Vec<factory_core::services::MountSpec>,
) -> Result<String, ServerFnError> {
    use factory_core::services::ServiceScope;

    let Some(kind) = ServiceScope::from_wire(&scope) else {
        return Err(ServerFnError::new(format!(
            "`{scope}` is not a level a shared folder can be kept at."
        )));
    };

    let scope = match kind {
        ServiceScope::Host => crate::services::Scope::Host,
        ServiceScope::City => {
            let kingdom = lock()?;
            let Some(city) = city
                .map(factory_core::CityId::new)
                .and_then(|id| kingdom.city(&id).cloned())
            else {
                return Err(ServerFnError::new(
                    "A folder that belongs to one project needs a project. \
                     Pick one, or share it with the whole machine instead.",
                ));
            };
            crate::services::Scope::City(city.checkout(&kingdom.root))
        }
    };

    let mut written = None;
    for spec in &folders {
        written = Some(
            crate::services::declare_mount(&scope, spec)
                .map_err(|e| ServerFnError::new(e.to_string()))?,
        );
    }

    written
        .map(|path| path.to_string_lossy().to_string())
        .ok_or_else(|| ServerFnError::new("That offer named no folders."))
}

/// Stops sharing folders with sealed plans, by removing them from a manifest.
///
/// The inverse of [`declare_mount`], and it takes the same shape for the same
/// reason: an offer is a *set* of folders, and clearing half of a toolchain
/// would leave a `cargo` with no `~/.rustup` -- worse than either sharing it or
/// not.
///
/// Withdrawing a folder that is not there succeeds, doing nothing. A checkbox
/// pressed twice, or one drawn from an answer that has since gone stale, should
/// not earn the user an error about a state he already wanted.
#[server(WithdrawMount, "/api")]
pub async fn withdraw_mount(
    scope: String,
    city: Option<String>,
    folders: Vec<factory_core::services::MountSpec>,
) -> Result<String, ServerFnError> {
    use factory_core::services::ServiceScope;

    let Some(kind) = ServiceScope::from_wire(&scope) else {
        return Err(ServerFnError::new(format!(
            "`{scope}` is not a level a shared folder can be kept at."
        )));
    };

    let scope = match kind {
        ServiceScope::Host => crate::services::Scope::Host,
        ServiceScope::City => {
            let kingdom = lock()?;
            let Some(city) = city
                .map(factory_core::CityId::new)
                .and_then(|id| kingdom.city(&id).cloned())
            else {
                return Err(ServerFnError::new(
                    "A folder that belongs to one project needs a project.",
                ));
            };
            crate::services::Scope::City(city.checkout(&kingdom.root))
        }
    };

    let mut written = None;
    for spec in &folders {
        written = Some(
            crate::services::withdraw_mount(&scope, spec)
                .map_err(|e| ServerFnError::new(e.to_string()))?,
        );
    }

    written
        .map(|path| path.to_string_lossy().to_string())
        .ok_or_else(|| ServerFnError::new("That offer named no folders."))
}

/// Declares a new shared resource, writing it to the manifest its scope keeps.
///
/// Returns the path written to, which is the thing the user needs next: the
/// file is the source of truth and editing it by hand is the supported way to
/// change or remove what is there.
///
/// # Why the city is a `CityId` and not a path
///
/// The browser cannot be trusted with a filesystem path -- that is the whole
/// reason the opening screen asks the user to type one rather than accepting
/// one from a page. A city id is resolved against the open kingdom here, so the
/// only paths this can write to are a city of the kingdom he opened, or his own
/// profile.
///
/// # Why it takes the whole spec
///
/// It used to take six scalars, and half of them -- image, volume -- are fields
/// only a container has. A second kind would have meant either another argument
/// nothing else uses or a second server function, where the typed spec already
/// says exactly what was declared. The form builds the same value it renders in
/// the preview, so what he is shown is what is written.
///
/// Validated here rather than trusted: the spec crosses the wire, so it is
/// rendered and parsed before anything is written -- which `declare` does, on
/// the whole file.
#[server(DeclareSharedResource, "/api")]
pub async fn declare_shared_resource(
    scope: String,
    city: Option<String>,
    spec: factory_core::ServiceSpec,
) -> Result<String, ServerFnError> {
    use factory_core::services::ServiceScope;

    let Some(kind) = ServiceScope::from_wire(&scope) else {
        return Err(ServerFnError::new(format!(
            "`{scope}` is not a level a shared resource can run at."
        )));
    };

    let scope = match kind {
        ServiceScope::Host => crate::services::Scope::Host,
        ServiceScope::City => {
            let kingdom = lock()?;
            let Some(city) = city
                .map(factory_core::CityId::new)
                .and_then(|id| kingdom.city(&id).cloned())
            else {
                return Err(ServerFnError::new(
                    "A resource that belongs to one project needs a project. \
                     Pick one, or share it with the whole machine instead.",
                ));
            };
            crate::services::Scope::City(city.checkout(&kingdom.root))
        }
    };

    let path =
        crate::services::declare(&scope, &spec).map_err(|e| ServerFnError::new(e.to_string()))?;
    Ok(path.to_string_lossy().to_string())
}
