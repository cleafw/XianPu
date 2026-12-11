use semver::Version;
use std::{sync::Mutex, time::Duration};
use tauri::{ipc::Channel, AppHandle, State, Url};
use tauri_plugin_updater::{Update, UpdaterExt};

#[cfg(windows)]
mod quark;

const GITHUB: &str = "https://github.com/cleafw/XianPu/releases/latest/download/latest.json";

#[derive(Default)]
pub struct Pending(Mutex<Vec<Candidate>>);

#[derive(Clone)]
enum Candidate {
    Remote {
        update: Box<Update>,
        channel: &'static str,
    },
    #[cfg(windows)]
    Quark(quark::Package),
}

impl Candidate {
    fn version(&self) -> Version {
        match self {
            Self::Remote { update, .. } => update
                .version
                .parse()
                .expect("updater validated its release version"),
            #[cfg(windows)]
            Self::Quark(package) => package.version.clone(),
        }
    }

    fn release(&self) -> Release {
        let (notes, channel) = match self {
            Self::Remote { update, channel } => (update.body.clone(), *channel),
            #[cfg(windows)]
            Self::Quark(package) => (None, package.channel()),
        };
        Release {
            version: self.version().to_string(),
            notes,
            channel,
        }
    }
}

#[derive(serde::Serialize)]
struct Release {
    version: String,
    notes: Option<String>,
    channel: &'static str,
}

#[derive(serde::Serialize)]
pub struct Check {
    release: Option<Release>,
    checked: bool,
    errors: Vec<String>,
}

async fn online(
    app: &AppHandle,
    endpoint: &str,
    channel: &'static str,
) -> Result<Vec<Candidate>, String> {
    let url = Url::parse(endpoint).map_err(super::io_error)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Invalid HTTPS update manifest URL.".into());
    }
    let updater = app
        .updater_builder()
        .endpoints(vec![url])
        .map_err(super::io_error)?
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(super::io_error)?;
    Ok(updater
        .check()
        .await
        .map_err(super::io_error)?
        .into_iter()
        .map(|update| Candidate::Remote {
            update: Box::new(update),
            channel,
        })
        .collect())
}

#[tauri::command]
pub async fn check_update(
    app: AppHandle,
    state: State<'_, Pending>,
    mirror: String,
    quark_share: String,
    local_folder: String,
) -> Result<Check, String> {
    let mirror = if mirror.is_empty() {
        option_env!("LEAF_NOTATION_UPDATE_MIRROR").unwrap_or("")
    } else {
        &mirror
    };
    let mut results = Vec::new();
    #[cfg(windows)]
    {
        let current = app.package_info().version.clone();
        if !local_folder.is_empty() {
            let local = quark::local(std::path::Path::new(&local_folder), &current)
                .map(|packages| packages.into_iter().map(Candidate::Quark).collect());
            results.push(("Local folder", local));
        }
        let share = if quark_share.is_empty() {
            option_env!("LEAF_NOTATION_QUARK_SHARE").unwrap_or("")
        } else {
            &quark_share
        };
        let cloud = async {
            quark::cloud(share, &current)
                .await
                .map(|packages| packages.into_iter().map(Candidate::Quark).collect())
        };
        let mirror_check = async { online(&app, mirror, "mirror").await };
        let github = online(&app, GITHUB, "github");
        let (cloud, domestic, github) = tokio::join!(
            async {
                if share.is_empty() {
                    None
                } else {
                    Some(cloud.await)
                }
            },
            async {
                if mirror.is_empty() {
                    None
                } else {
                    Some(mirror_check.await)
                }
            },
            github,
        );
        results.extend(cloud.map(|result| ("Quark Drive", result)));
        results.extend(domestic.map(|result| ("Mirror", result)));
        results.push(("GitHub", github));
    }
    #[cfg(not(windows))]
    {
        let _ = (&quark_share, &local_folder);
        if !mirror.is_empty() {
            results.push(("Mirror", online(&app, mirror, "mirror").await));
        }
        results.push(("GitHub", online(&app, GITHUB, "github").await));
    }

    let mut updates = Vec::new();
    let mut errors = Vec::new();
    let mut checked = false;
    for (source, result) in results {
        match result {
            Ok(candidates) => {
                checked = true;
                updates.extend(candidates);
            }
            Err(error) => errors.push(format!("{source}: {error}")),
        }
    }
    updates.sort_by_cached_key(|update| std::cmp::Reverse(update.version()));
    let release = updates.first().map(Candidate::release);
    *state.0.lock().map_err(super::io_error)? = updates;
    Ok(Check {
        release,
        checked,
        errors,
    })
}

#[derive(serde::Serialize, Clone)]
pub struct Progress {
    received: u64,
    total: Option<u64>,
}

#[tauri::command]
pub async fn install_update(
    app: AppHandle,
    state: State<'_, Pending>,
    version: String,
    progress: Channel<Progress>,
) -> Result<(), String> {
    let version = version.parse::<Version>().map_err(super::io_error)?;
    let updates = state.0.lock().map_err(super::io_error)?.clone();
    let mut errors = Vec::new();
    for candidate in updates
        .into_iter()
        .filter(|candidate| candidate.version() == version)
    {
        let result = match candidate {
            Candidate::Remote { mut update, .. } => {
                update.timeout = Some(Duration::from_secs(600));
                let mut received = 0;
                update
                    .download_and_install(
                        |bytes, total| {
                            received += bytes as u64;
                            let _ = progress.send(Progress { received, total });
                        },
                        || {},
                    )
                    .await
                    .map_err(super::io_error)
            }
            #[cfg(windows)]
            Candidate::Quark(package) => package.install(&app).await,
        };
        match result {
            Ok(()) => return Ok(()),
            Err(error) => errors.push(error),
        }
    }
    Err(if errors.is_empty() {
        "Update no longer available".into()
    } else {
        errors.join("\n")
    })
}
