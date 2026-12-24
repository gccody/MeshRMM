use std::time::{Duration, Instant};

use anyhow::{Context, bail};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(windows)]
pub use windows::*;

/// How long an update download may go without receiving anything.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an update download may take while it keeps arriving. The session
/// was authorized before the update started, and the server waits 15 minutes
/// for the viewer to join it.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The client updates are downloaded with. A slow connection may take its
/// time, but one that has stopped sending is given up on.
pub(super) fn http_client() -> anyhow::Result<reqwest::Client> {
    http_client_within(STALL_TIMEOUT, DOWNLOAD_TIMEOUT)
}

fn http_client_within(stall: Duration, total: Duration) -> anyhow::Result<reqwest::Client> {
    crate::http::client_builder()
        .connect_timeout(stall)
        .read_timeout(stall)
        .timeout(total)
        .build()
        .context("failed to create client update HTTP client")
}

/// How much of a download has arrived.
#[derive(Clone, Copy)]
pub(super) struct Progress {
    downloaded: u64,
    total: Option<u64>,
}

impl Progress {
    fn status(self, version: &str) -> crate::launch_status::LaunchStatus {
        crate::launch_status::LaunchStatus::DownloadingUpdate {
            version: version.to_owned(),
            downloaded: self.downloaded,
            total: self.total,
        }
    }
}

/// Downloads at most `maximum` bytes, reporting progress after each chunk.
pub(super) async fn download(
    http: &reqwest::Client,
    url: &str,
    maximum: usize,
    mut progress: impl FnMut(Progress),
) -> anyhow::Result<Vec<u8>> {
    let mut response = http.get(url).send().await?.error_for_status()?;
    let total = response.content_length();
    if total.is_some_and(|length| length > maximum as u64) {
        anyhow::bail!("download exceeds the {maximum}-byte size limit");
    }
    let mut contents = Vec::new();
    progress(Progress {
        downloaded: 0,
        total,
    });
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > maximum.saturating_sub(contents.len()) {
            anyhow::bail!("download exceeds the {maximum}-byte size limit");
        }
        contents.extend_from_slice(&chunk);
        progress(Progress {
            downloaded: contents.len() as u64,
            total,
        });
    }
    Ok(contents)
}

/// How old an update's working folder is before it counts as left behind. An
/// update takes a minute or two once it is downloaded, and nothing else shows
/// whether another viewer's is still running.
#[cfg(any(target_os = "macos", test))]
const LEFTOVER_AGE: Duration = Duration::from_secs(60 * 60);

/// Removes the folders in `parent` named `<prefix><process ID>-<Unix
/// milliseconds>` that an interrupted update left behind.
#[cfg(any(target_os = "macos", test))]
fn remove_leftover_folders(parent: &std::path::Path, prefix: &str, now: std::time::SystemTime) {
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let created = name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix)?.split_once('-')?.1.parse().ok())
            .and_then(|created| std::time::UNIX_EPOCH.checked_add(Duration::from_millis(created)));
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !created
                .and_then(|created| now.duration_since(created).ok())
                .is_some_and(|age| age >= LEFTOVER_AGE)
        {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_dir_all(&path) {
            Ok(()) => tracing::info!(path = %path.display(), "removed a leftover client update"),
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "could not remove a leftover client update");
            }
        }
    }
}

/// Wait for application initialization, rather than merely process creation.
pub(super) fn launch_verified(command: std::process::Command) -> anyhow::Result<()> {
    launch_verified_with(command, &std::env::current_exe()?.with_extension("ready"))
}

fn launch_verified_with(
    mut command: std::process::Command,
    ready: &std::path::Path,
) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(ready);
    let mut child = command
        .env("MESHRMM_UPDATE_READY_FILE", ready)
        .spawn()
        .context("could not start the updated viewer")?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let exited = child.try_wait()?;
        // Check readiness after the exit status: a viewer can acknowledge and
        // exit between two polls, for example when its session request fails.
        if ready.is_file() {
            let _ = std::fs::remove_file(ready);
            return Ok(());
        }
        if let Some(status) = exited {
            bail!("updated viewer exited before readiness: {status}");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("updated viewer did not acknowledge readiness");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
mod download_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PIECES: usize = 12;

    /// Answers one request with [`PIECES`] bytes, each after `pause`, and
    /// then stops sending for good once `stall_after` of them are sent.
    async fn slow_server(pause: Duration, stall_after: usize) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream.read(&mut [0; 4096]).await;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {PIECES}\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
            for _ in 0..stall_after.min(PIECES) {
                tokio::time::sleep(pause).await;
                if stream.write_all(b"x").await.is_err() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        });
        format!("http://{address}/update")
    }

    async fn fetch(url: &str, stall: Duration, total: Duration) -> anyhow::Result<Vec<u8>> {
        let _ = meshrmm_signaling_client::tls::ring_provider().install_default();
        let http = http_client_within(stall, total)?;
        download(&http, url, PIECES, |_| {}).await
    }

    #[tokio::test]
    async fn a_slow_download_goes_on_while_it_makes_progress() {
        let stall = Duration::from_secs(1);
        let url = slow_server(Duration::from_millis(150), PIECES).await;
        let started = Instant::now();
        let contents = fetch(&url, stall, Duration::from_secs(60)).await.unwrap();
        assert_eq!(contents, [b'x'; PIECES]);
        assert!(started.elapsed() > stall);
    }

    #[tokio::test]
    async fn a_download_that_stops_or_never_ends_is_given_up_on() {
        let short = Duration::from_millis(500);
        let long = Duration::from_secs(60);
        let stalled = slow_server(Duration::ZERO, 3).await;
        let endless = slow_server(Duration::from_millis(150), PIECES).await;
        for (url, stall, total) in [(stalled, short, long), (endless, long, short)] {
            let started = Instant::now();
            assert!(fetch(&url, stall, total).await.is_err());
            assert!(started.elapsed() < Duration::from_secs(20));
        }
    }
}

#[cfg(test)]
mod leftover_tests {
    use super::*;

    #[test]
    fn only_old_update_folders_are_removed() {
        let root =
            std::env::temp_dir().join(format!("meshrmm-update-leftovers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for name in [
            "client-update-7-1000000",
            // An update that may still be running.
            "client-update-7-5000000",
            "client-update-notes",
            "recordings",
        ] {
            std::fs::create_dir_all(root.join(name).join("inside")).unwrap();
        }
        std::fs::write(root.join("client-update-8-1000000"), b"a file").unwrap();

        let now = std::time::UNIX_EPOCH + Duration::from_millis(1_000_000) + LEFTOVER_AGE;
        remove_leftover_folders(&root, "client-update-", now);
        let mut left = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        left.sort();
        assert_eq!(
            left,
            [
                "client-update-7-5000000",
                "client-update-8-1000000",
                "client-update-notes",
                "recordings"
            ]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn ready_file(test: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("meshrmm-{test}-{}.ready", std::process::id()))
    }

    #[test]
    fn a_viewer_that_acknowledges_and_exits_at_once_is_success() {
        let ready = ready_file("acknowledged");
        let mut command = std::process::Command::new("/bin/sh");
        command.args([
            "-c",
            "printf ready > \"$MESHRMM_UPDATE_READY_FILE\"; exit 3",
        ]);
        launch_verified_with(command, &ready).unwrap();
        assert!(!ready.exists());
    }

    #[test]
    fn a_spawned_process_that_exits_without_readiness_is_not_success() {
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "exit 7"]);
        let error = launch_verified_with(command, &ready_file("silent")).unwrap_err();
        assert!(error.to_string().contains("before readiness"));
    }
}
