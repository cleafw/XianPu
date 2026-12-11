use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tauri::{AppHandle, Url};

const PREFIX: &str = "Leaf Notation_";
const SUFFIX: &str = "_x64-setup.exe";
const MAX_INSTALLER: u64 = 512 * 1024 * 1024;
const MAX_SIGNATURE: u64 = 8192;
const CLI_LAUNCHER: &str = r#"
export OPENCLAW_RUNTIME_DIR="$PWD"
for base in "$HOME/.agents/skills" "$HOME/.codex/skills"; do
    entry="$base/quarkclouddrive/scripts/quark-drive.cjs"
    if [ -f "$entry" ]; then exec node "$entry" "$@"; fi
done
if [ -f "$HOME/.quarkclouddrive/scripts/quark-drive.cjs" ]; then
    exec node "$HOME/.quarkclouddrive/scripts/quark-drive.cjs" "$@"
fi
exec quarkclouddrive "$@"
"#;

#[derive(Clone)]
pub struct Package {
    pub version: Version,
    name: String,
    source: Source,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Source {
    Local(PathBuf),
    Share {
        url: Url,
        installer: String,
        signature: String,
    },
}

fn version_of(name: &str) -> Option<Version> {
    let version = name
        .strip_prefix(PREFIX)?
        .strip_suffix(SUFFIX)?
        .parse::<Version>()
        .ok()?;
    (version.pre.is_empty() && version.build.is_empty()).then_some(version)
}

fn signature_name(name: &str) -> String {
    format!("{name}.sig")
}

pub fn local(folder: &Path, current: &Version) -> Result<Vec<Package>, String> {
    if !folder.is_absolute() {
        return Err("The update folder must be an absolute path.".into());
    }
    Ok(fs::read_dir(folder)
        .map_err(super::super::io_error)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            let version = version_of(&name)?;
            let sig = folder.join(signature_name(&name));
            let sig_size = sig.metadata().ok()?.len();
            let size = entry.metadata().ok()?.len();
            if &version <= current
                || !(1..=MAX_SIGNATURE).contains(&sig_size)
                || !(1..=MAX_INSTALLER).contains(&size)
            {
                return None;
            }
            Some(Package {
                version,
                name,
                source: Source::Local(folder.to_owned()),
            })
        })
        .collect())
}

fn share_url(link: &str) -> Result<Url, String> {
    let url = Url::parse(link).map_err(super::super::io_error)?;
    let share_id = url
        .path()
        .strip_prefix("/s/")
        .unwrap_or("")
        .trim_end_matches('/');
    if url.scheme() != "https"
        || url.host_str() != Some("pan.quark.cn")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !valid_id(share_id)
    {
        return Err("Expected a https://pan.quark.cn/s/… folder share link.".into());
    }
    Ok(url)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

async fn wsl(cwd: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    let system_root =
        std::env::var_os("SystemRoot").ok_or("Windows system folder is unavailable.")?;
    let output = tokio::time::timeout(
        timeout,
        tokio::process::Command::new(PathBuf::from(system_root).join("System32/wsl.exe"))
            .arg("--cd")
            .arg(cwd)
            .arg("--exec")
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .creation_flags(CREATE_NO_WINDOW)
            .output(),
    )
    .await
    .map_err(|_| "Quark Drive did not respond in time.")?
    .map_err(super::super::io_error)?;
    if !output.status.success() && output.stdout.is_empty() {
        return Err(
            "Open WSL and verify that the official Quark Drive CLI is installed and signed in."
                .into(),
        );
    }
    String::from_utf8(output.stdout).map_err(|_| "Quark Drive CLI returned invalid UTF-8.".into())
}

async fn cli(cwd: &Path, command: &str, args: &[&str], timeout_secs: u64) -> Result<Value, String> {
    let mut argv = vec!["/bin/sh", "-c", CLI_LAUNCHER, "leaf-update", command];
    argv.extend_from_slice(args);
    let stdout = wsl(cwd, &argv, Duration::from_secs(timeout_secs)).await?;
    let result = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|row| row["type"] == "result" && row["action"] == command)
        .ok_or_else(|| {
            format!("No result from Quark Drive ({command}). Check WSL and Quark login.")
        })?;
    if result["code"] != 0 {
        return Err(format!("Quark Drive {command} failed ({}). Check sign-in, sharing permissions and storage space.", result["code"]));
    }
    Ok(result["data"].clone())
}

#[derive(Deserialize)]
struct CloudFile {
    fid: String,
    filename: String,
    file_type: String,
    #[serde(default)]
    size: u64,
}

async fn listing(
    cwd: &Path,
    command: &str,
    url: &Url,
    query: &[&str],
) -> Result<Vec<CloudFile>, String> {
    const SIZE: usize = 50;
    let mut files = Vec::new();
    for page in 1..=10 {
        let page = page.to_string();
        let size = SIZE.to_string();
        let mut args = vec!["--url", url.as_str(), "--page", &page, "--size", &size];
        args.extend_from_slice(query);
        let data = cli(cwd, command, &args, 15).await?;
        let batch: Vec<CloudFile> =
            serde_json::from_value(data["files"].clone()).map_err(super::super::io_error)?;
        let last_page = batch.len() < SIZE;
        let old_len = files.len();
        files.extend(batch.into_iter().filter(|file| valid_id(&file.fid)));
        if last_page {
            return Ok(files);
        }
        if old_len == files.len() {
            break;
        }
    }
    Err(
        "Quark update share is too large to scan. Keep recent installers in a dedicated share."
            .into(),
    )
}

fn packages(files: Vec<CloudFile>, url: &Url, current: &Version) -> Vec<Package> {
    let by_name: HashMap<_, _> = files
        .iter()
        .filter(|f| f.file_type == "1")
        .map(|f| (f.filename.as_str(), f))
        .collect();
    by_name
        .values()
        .filter_map(|file| {
            let version = version_of(&file.filename)?;
            let sig = by_name.get(signature_name(&file.filename).as_str())?;
            if &version <= current
                || !(1..=MAX_INSTALLER).contains(&file.size)
                || !(1..=MAX_SIGNATURE).contains(&sig.size)
            {
                return None;
            }
            Some(Package {
                version,
                name: file.filename.clone(),
                source: Source::Share {
                    url: url.clone(),
                    installer: file.fid.clone(),
                    signature: sig.fid.clone(),
                },
            })
        })
        .collect()
}

pub async fn cloud(link: &str, current: &Version) -> Result<Vec<Package>, String> {
    let url = share_url(link)?;
    let work = tempfile::tempdir().map_err(super::super::io_error)?;
    // A versioned installer and its detached signature live together in the share.
    let query = ["--keyword", "Leaf Notation"];
    let deadline = Duration::from_secs(25);
    let (root, searched) = tokio::join!(
        tokio::time::timeout(deadline, listing(work.path(), "share-detail", &url, &[])),
        tokio::time::timeout(deadline, listing(work.path(), "share-search", &url, &query)),
    );
    let root = root.unwrap_or_else(|_| Err("Quark share listing timed out.".into()));
    let searched = searched.unwrap_or_else(|_| Err("Quark share search timed out.".into()));
    match (root, searched) {
        (Ok(root), Ok(found)) => {
            let mut seen = HashSet::new();
            Ok(packages(root, &url, current)
                .into_iter()
                .chain(packages(found, &url, current))
                .filter(|package| seen.insert(package.source.clone()))
                .collect())
        }
        (Ok(files), Err(_)) | (Err(_), Ok(files)) => Ok(packages(files, &url, current)),
        (Err(root), Err(search)) => Err(format!("{root}\n{search}")),
    }
}

async fn fetch(
    work: &Path,
    url: &Url,
    installer: &str,
    signature: &str,
    name: &str,
) -> Result<PathBuf, String> {
    let scratch = format!(
        "Leaf Notation Updates/{}",
        work.file_name()
            .and_then(|s| s.to_str())
            .ok_or("Invalid temporary folder.")?
    );
    let created = cli(work, "create-folder", &["--dir-path", &scratch], 25).await?;
    let folder = created["fid"]
        .as_str()
        .filter(|id| valid_id(id))
        .ok_or("Quark Drive did not return a staging folder.")?;
    let ids = format!("{installer},{signature}");
    cli(
        work,
        "saveas",
        &[
            "--url",
            url.as_str(),
            "--fid-list",
            &ids,
            "--to-pdir-fid",
            folder,
        ],
        180,
    )
    .await?;

    // After saving a share, the new files have account-specific FIDs.
    let data = cli(work, "browse", &["--parent-fid", folder], 25).await?;
    let files: Vec<CloudFile> =
        serde_json::from_value(data["file_list"].clone()).map_err(super::super::io_error)?;
    let find = |expected: &str| -> Result<&str, String> {
        files
            .iter()
            .find(|file| file.file_type == "1" && file.filename == expected && valid_id(&file.fid))
            .map(|file| file.fid.as_str())
            .ok_or_else(|| format!("Missing Quark update file: {expected}"))
    };
    let signature_file = signature_name(name);
    let transfer = cli(
        work,
        "read-file",
        &[find(&signature_file)?, find(name)?],
        600,
    )
    .await?;
    if transfer["successCount"] != 2 || transfer["failCount"] != 0 {
        return Err("Quark Drive did not download both update files.".into());
    }
    Ok(work.join(".quarkclouddrive"))
}

fn read_limited(path: &Path, max: u64) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut data = Vec::new();
    file.take(max + 1).read_to_end(&mut data)?;
    if data.is_empty() || data.len() as u64 > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid update file size",
        ));
    }
    Ok(data)
}

fn verified_installer(
    folder: &Path,
    name: &str,
    version: &Version,
    pubkey: &str,
) -> Result<Vec<u8>, String> {
    let signature = read_limited(&folder.join(signature_name(name)), MAX_SIGNATURE)
        .map_err(super::super::io_error)?;
    let decode = |bytes: &[u8]| -> Result<String, String> {
        let encoded = std::str::from_utf8(bytes)
            .map_err(super::super::io_error)?
            .trim();
        String::from_utf8(STANDARD.decode(encoded).map_err(super::super::io_error)?)
            .map_err(super::super::io_error)
    };
    let signature = Signature::decode(&decode(&signature)?).map_err(super::super::io_error)?;
    let public_key =
        PublicKey::decode(&decode(pubkey.as_bytes())?).map_err(super::super::io_error)?;
    let data = read_limited(&folder.join(name), MAX_INSTALLER).map_err(super::super::io_error)?;
    public_key
        .verify(&data, &signature, true)
        .map_err(super::super::io_error)?;
    let signed_version = signature
        .trusted_comment()
        .split('\t')
        .find_map(|field| field.strip_prefix("version:"))
        .and_then(|value| value.trim_start_matches('v').parse::<Version>().ok());
    if signed_version.as_ref() != Some(version) || !data.starts_with(b"MZ") {
        return Err("The signed installer does not match the advertised Windows release.".into());
    }
    Ok(data)
}

impl Package {
    pub fn channel(&self) -> &'static str {
        match self.source {
            Source::Local(_) => "local",
            Source::Share { .. } => "quark",
        }
    }

    pub async fn install(self, app: &AppHandle) -> Result<(), String> {
        let work = tempfile::tempdir().map_err(super::super::io_error)?;
        let folder = match self.source {
            Source::Local(folder) => folder,
            Source::Share {
                url,
                installer,
                signature,
            } => fetch(work.path(), &url, &installer, &signature, &self.name).await?,
        };
        let pubkey = app
            .config()
            .plugins
            .0
            .get("updater")
            .and_then(|config| config["pubkey"].as_str())
            .ok_or("Missing update verification key.")?
            .to_owned();
        let verified = tauri::async_runtime::spawn_blocking(move || {
            verified_installer(&folder, &self.name, &self.version, &pubkey)
        })
        .await
        .map_err(super::super::io_error)??;
        // Only the verified bytes reach the executable staged for the Windows installer.
        let mut staged = tempfile::Builder::new()
            .prefix("LeafNotationUpdate-")
            .suffix(".exe")
            .tempfile()
            .map_err(super::super::io_error)?;
        staged
            .write_all(&verified)
            .map_err(super::super::io_error)?;
        let (file, path) = staged.keep().map_err(super::super::io_error)?;
        drop(file);
        let wide: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        use windows_sys::{
            w,
            Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOW},
        };
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                w!("open"),
                wide.as_ptr(),
                w!("/P /UPDATE /R"),
                std::ptr::null(),
                SW_SHOW,
            )
        };
        if result as isize <= 32 {
            let _ = fs::remove_file(&path);
            return Err(format!(
                "Windows could not start the installer ({})",
                result as isize
            ));
        }
        app.exit(0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tauri signed these fixture bytes using a disposable key and --app-version 0.4.1.
    const FIXTURE_KEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDc0RUQ3MjIxOEM3NjFBQTIKUldTaUduYU1JWEx0ZEluUXhFdEoyUEo3V1QzcG1LOG4wL0x0ZlQ5RlQ3KzIwb2VjM0pCWmNxOXIK";
    const FIXTURE_SIG: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVTaUduYU1JWEx0ZEhuL2lFZUdpZldyaUxVSTVMelB1cVhIKzhFZm13T3JZcWFJc3k2d09yeXFOVFlXK1YrQ0hDN1FrVEIyWi8xRk9UWFZHZ2hQYlQ3OTF1ZUlDcHNhZmdNPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzk1MTY1MTM4CWZpbGU6TGVhZiBOb3RhdGlvbl8wLjQuMV94NjQtc2V0dXAuZXhlCXZlcnNpb246MC40LjEKcDZJSjl4K3J5Q3k0R3l1MFljeWpHTEkrcG9CZjBMZDh1dlJuL3RXYVZnbVYzbEE3TEE5MEtyQUhEOHRkTU14TFYvTTlKc0NwU29DQXRhaG1PbU1IQ3c9PQo=";

    #[test]
    fn installer_signature_binds_the_version_and_payload() {
        let dir = tempfile::tempdir().unwrap();
        let name = "Leaf Notation_0.4.1_x64-setup.exe";
        let file = dir.path().join(name);
        let bytes = b"MZ test fixture, never executable";
        fs::write(&file, bytes).unwrap();
        fs::write(dir.path().join(signature_name(name)), FIXTURE_SIG).unwrap();
        assert_eq!(
            verified_installer(dir.path(), name, &Version::new(0, 4, 1), FIXTURE_KEY).unwrap(),
            bytes
        );
        assert!(verified_installer(dir.path(), name, &Version::new(0, 4, 2), FIXTURE_KEY).is_err());
        fs::write(file, b"MZ tampered payload").unwrap();
        assert!(verified_installer(dir.path(), name, &Version::new(0, 4, 1), FIXTURE_KEY).is_err());
    }

    #[test]
    fn discovery_requires_a_newer_installer_and_matching_signature() {
        let dir = tempfile::tempdir().unwrap();
        let names = [
            "Leaf Notation_0.4.1_x64-setup.exe",
            "Leaf Notation_0.4.1_x64-setup.exe.sig",
            "Leaf Notation_0.4.2_x64-setup.exe",
        ];
        for name in names {
            fs::write(dir.path().join(name), b"fixture").unwrap();
        }
        let current = Version::new(0, 4, 0);
        let shared = names
            .iter()
            .enumerate()
            .map(|(id, name)| CloudFile {
                fid: id.to_string(),
                filename: (*name).into(),
                file_type: "1".into(),
                size: 7,
            })
            .collect();
        let url = share_url("https://pan.quark.cn/s/fixture?pwd=1234").unwrap();
        for candidates in [
            local(dir.path(), &current).unwrap(),
            packages(shared, &url, &current),
        ] {
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].version, Version::new(0, 4, 1));
        }
        assert!(local(dir.path(), &Version::new(0, 4, 1))
            .unwrap()
            .is_empty());
        assert!(share_url("https://pan.quark.cn.example.test/s/fixture").is_err());
    }
}
