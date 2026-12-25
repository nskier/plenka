use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tokio::net::UnixStream;
use tokio::process::Command;

use super::negotiate::{PlayOptions, PlaylistEntry};
use super::trickplay::TrickplayBuffers;

/// RAII owner of per-playback mpv process and runtime filesystem artifacts.
///
/// Dropping `PlaybackResources` terminates any still-running child process and
/// removes temporary playlist files, the IPC socket, the trickplay adapter
/// directory, and any `/tmp` runtime fallback directory.
pub struct PlaybackResources {
    socket_path: PathBuf,
    playlist_files: Vec<(PathBuf, bool)>,
    trickplay_dir: Option<PathBuf>,
    runtime_fallback_dir: Option<PathBuf>,
    pub(crate) child: Option<tokio::process::Child>,
}

impl PlaybackResources {
    pub fn new(
        socket_path: PathBuf,
        playlist_files: Vec<(PathBuf, bool)>,
        trickplay_dir: Option<PathBuf>,
        runtime_fallback_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            socket_path,
            playlist_files,
            trickplay_dir,
            runtime_fallback_dir,
            child: None,
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn playlist_files(&self) -> &[(PathBuf, bool)] {
        &self.playlist_files
    }

    pub fn runtime_dir(&self) -> PathBuf {
        self.socket_path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir)
    }

    pub fn track_playlist_file(&mut self, path: PathBuf, before: bool) {
        self.playlist_files.push((path, before));
    }

    pub fn trickplay_dir(&self) -> Option<&Path> {
        self.trickplay_dir.as_deref()
    }

    pub fn set_child(&mut self, child: tokio::process::Child) {
        self.child = Some(child);
    }

    pub fn clear_child(&mut self) {
        self.child = None;
    }

    pub async fn terminate_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill().await;
            }
            let _ = child.wait().await;
        }
    }

    pub fn cleanup_files(&self) {
        let _ = std::fs::remove_file(&self.socket_path);
        for (path, _) in &self.playlist_files {
            let _ = std::fs::remove_file(path);
        }
        if let Some(dir) = &self.trickplay_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(dir) = &self.runtime_fallback_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl Drop for PlaybackResources {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            let _ = child.try_wait();
        }
        self.cleanup_files();
    }
}

pub fn playlist_contents(entries: &[PlaylistEntry], start: usize, end: usize) -> String {
    let mut playlist = String::from("#EXTM3U\n");
    for entry in &entries[start..end] {
        let title = entry.options.title.replace(['\r', '\n'], " ");
        playlist.push_str(&format!("#EXTINF:-1,{title}\n{}\n", entry.decision.url));
    }
    playlist
}

pub fn mpv_arguments(
    url: &str,
    socket_path: &str,
    auth_header: &str,
    opts: &PlayOptions,
    trickplay_dir: Option<&Path>,
    include_start: bool,
) -> Vec<String> {
    let mut args = vec![
        url.to_string(),
        format!("--force-media-title={}", opts.title),
        format!("--input-ipc-server={socket_path}"),
        format!(
            "--http-header-fields=Authorization: {}",
            auth_header.replace(',', "\\,")
        ),
    ];
    if let Some(dir) = trickplay_dir {
        args.push(format!("--script={}", dir.join("thumbfast.lua").display()));
    }
    if opts.subtitle_off {
        args.push("--sid=no".to_string());
    }
    if include_start {
        if let Some(ticks) = opts.resume_ticks {
            let secs = ticks as f64 / 10_000_000.0;
            args.push(format!("--start={secs}"));
        }
    }
    args
}

pub fn create_runtime_dir(unique: u128) -> Result<(PathBuf, Option<PathBuf>)> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty()) {
        return Ok((PathBuf::from(dir), None));
    }
    let fallback =
        std::env::temp_dir().join(format!("plenka-runtime-{}-{unique}", std::process::id()));
    create_private_dir(&fallback).context("creating fallback runtime directory")?;
    Ok((fallback.clone(), Some(fallback)))
}

pub fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().mode(0o700).create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)
    }
}

pub fn write_dynamic_playlist_file(
    runtime_dir: &Path,
    unique: u128,
    seq: usize,
    label: &str,
    entries: &[PlaylistEntry],
) -> Result<PathBuf> {
    let path = runtime_dir.join(format!("plenka-{unique}-{label}-{seq}.m3u8"));
    std::fs::write(&path, playlist_contents(entries, 0, entries.len()))
        .with_context(|| format!("writing dynamic {label} playlist"))?;
    Ok(path)
}

pub fn prepare_runtime_artifacts(
    entries: &[PlaylistEntry],
    start_index: usize,
    device_id: &str,
    unique: u128,
) -> Result<(PlaybackResources, Option<TrickplayBuffers>)> {
    prepare_runtime_artifacts_with_trickplay(entries, start_index, device_id, unique, false)
}

pub fn prepare_runtime_artifacts_with_trickplay(
    entries: &[PlaylistEntry],
    start_index: usize,
    device_id: &str,
    unique: u128,
    force_trickplay: bool,
) -> Result<(PlaybackResources, Option<TrickplayBuffers>)> {
    let (runtime_dir, runtime_fallback_dir) = create_runtime_dir(unique)?;
    let socket_path = runtime_dir.join(format!(
        "plenka-{}-{}-{unique}.sock",
        std::process::id(),
        device_id
    ));
    let _ = std::fs::remove_file(&socket_path);

    let mut playlist_files = Vec::new();
    let mut resources = PlaybackResources::new(socket_path, Vec::new(), None, runtime_fallback_dir);

    if start_index > 0 {
        let path = runtime_dir.join(format!("plenka-{unique}-before.m3u8"));
        std::fs::write(&path, playlist_contents(entries, 0, start_index))
            .context("writing earlier season episodes")?;
        playlist_files.push((path, true));
        resources.playlist_files = playlist_files.clone();
    }
    if start_index + 1 < entries.len() {
        let path = runtime_dir.join(format!("plenka-{unique}-after.m3u8"));
        std::fs::write(
            &path,
            playlist_contents(entries, start_index + 1, entries.len()),
        )
        .context("writing later season episodes")?;
        playlist_files.push((path, false));
        resources.playlist_files = playlist_files;
    }

    let has_trickplay = force_trickplay
        || entries
            .iter()
            .any(|entry| entry.options.trickplay.is_some());
    let trickplay_buffers = if has_trickplay {
        let buffers = super::trickplay::create_trickplay_buffers()?;
        if buffers.is_some() {
            let dir = runtime_dir.join(format!("jellyfin-mpv-trickplay-{unique}"));
            create_private_dir(&dir).context("creating trickplay directory")?;
            resources.trickplay_dir = Some(dir.clone());
            std::fs::write(dir.join("thumbfast.lua"), include_bytes!("thumbfast.lua"))
                .context("writing trickplay adapter")?;
        }
        buffers
    } else {
        None
    };

    Ok((resources, trickplay_buffers))
}

pub fn spawn_mpv(
    args: &[String],
    trickplay_buffers: Option<&TrickplayBuffers>,
) -> Result<tokio::process::Child> {
    let mut cmd = Command::new("mpv");
    cmd.args(args).kill_on_drop(true);

    #[cfg(target_os = "linux")]
    if let Some(fds) = trickplay_buffers.map(TrickplayBuffers::raw_fds) {
        // SAFETY: `pre_exec` runs in the forked child right before `execve`.
        // `fcntl` is async-signal-safe, and we clear `FD_CLOEXEC` only for the
        // two trickplay `memfd` descriptors intended for `mpv`.
        unsafe {
            cmd.pre_exec(move || {
                for fd in fds {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = trickplay_buffers;

    cmd.spawn()
        .context("failed to start mpv — is it installed?")
}

/// Poll until the mpv socket accepts connections, failing fast if mpv exits.
pub async fn wait_for_socket(path: &Path, child: &mut tokio::process::Child) -> Result<UnixStream> {
    let start = tokio::time::Instant::now();
    let deadline = start + Duration::from_secs(10);
    loop {
        if let Ok(stream) = UnixStream::connect(path).await {
            return Ok(stream);
        }
        if let Some(status) = child.try_wait().context("checking mpv process status")? {
            return Err(anyhow!(
                "mpv exited before opening its IPC socket ({status})"
            ));
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let elapsed = now.saturating_duration_since(start);
        let interval = if elapsed < Duration::from_millis(250) {
            Duration::from_millis(10)
        } else if elapsed < Duration::from_secs(1) {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(50)
        };
        tokio::time::sleep(interval.min(deadline - now)).await;
    }
    Err(anyhow!("mpv did not open its IPC socket"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{MediaSourceInfo, TrickplayInfo};
    use crate::playback::negotiate::{StreamDecision, PLAY_DIRECT, PLAY_DIRECT_STREAM};

    fn options() -> PlayOptions {
        PlayOptions {
            item_id: "item".into(),
            media_source_id: "source".into(),
            title: "Item".into(),
            aid: None,
            sid: None,
            subtitle_off: false,
            external_subtitles: Vec::new(),
            resume_ticks: None,
            play_method: PLAY_DIRECT_STREAM.into(),
            play_session_id: Some("play-session".into()),
            trickplay: None,
        }
    }

    #[test]
    fn season_playlist_file_contains_titles_before_entries_are_loaded() {
        let entry = |number: usize, title: &str| {
            let mut options = options();
            options.title = title.into();
            PlaylistEntry {
                decision: StreamDecision {
                    url: format!("https://server.test/episode-{number}"),
                    media_source: MediaSourceInfo::default(),
                    play_method: PLAY_DIRECT.into(),
                    play_session_id: None,
                    resumable_ticks: None,
                },
                options,
            }
        };
        let entries = [
            entry(1, "Episode 1"),
            entry(2, "Episode 2"),
            entry(3, "Episode\n3"),
        ];
        let before = playlist_contents(&entries, 0, 1);
        let after = playlist_contents(&entries, 2, 3);

        assert_eq!(
            before,
            "#EXTM3U\n#EXTINF:-1,Episode 1\nhttps://server.test/episode-1\n"
        );
        assert_eq!(
            after,
            "#EXTM3U\n#EXTINF:-1,Episode 3\nhttps://server.test/episode-3\n"
        );
    }

    #[test]
    fn subtitle_off_emits_sid_no_and_never_emits_selected_subtitle_or_raw_aid() {
        let mut opts = options();
        opts.aid = Some(7);
        opts.subtitle_off = true;
        opts.sid = Some(5);
        opts.resume_ticks = Some(125_000_000);
        let args = mpv_arguments(
            "https://server.test/video",
            "/tmp/mpv.sock",
            "fixture-auth",
            &opts,
            None,
            true,
        );

        assert_eq!(
            args,
            [
                "https://server.test/video",
                "--force-media-title=Item",
                "--input-ipc-server=/tmp/mpv.sock",
                "--http-header-fields=Authorization: fixture-auth",
                "--sid=no",
                "--start=12.5",
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--sid=5"));
        assert!(!args.iter().any(|arg| arg.starts_with("--aid=")));
    }

    #[test]
    fn selected_subtitle_and_audio_are_not_passed_as_raw_mpv_track_ids() {
        let mut opts = options();
        opts.aid = Some(3);
        opts.sid = Some(5);
        let args = mpv_arguments(
            "https://server.test/video",
            "/tmp/mpv.sock",
            "fixture-auth",
            &opts,
            None,
            true,
        );

        assert!(!args.iter().any(|arg| arg.starts_with("--sid=")));
        assert!(!args.iter().any(|arg| arg.starts_with("--aid=")));
    }

    #[test]
    fn mpv_authorization_header_escapes_list_separators() {
        let args = mpv_arguments(
            "https://server.test/video",
            "/tmp/mpv.sock",
            "MediaBrowser Client=\"Plenka\", Device=\"desktop\", DeviceId=\"id\", Version=\"0.1\", Token=\"fixture\"",
            &options(),
            None,
            true,
        );

        assert!(args.iter().any(|arg| {
            arg == "--http-header-fields=Authorization: MediaBrowser Client=\"Plenka\"\\, Device=\"desktop\"\\, DeviceId=\"id\"\\, Version=\"0.1\"\\, Token=\"fixture\""
        }));
    }

    #[test]
    fn trickplay_adapter_is_loaded_only_when_available() {
        let mut opts = options();
        let without = mpv_arguments("video", "socket", "auth", &opts, None, true);
        assert!(!without.iter().any(|arg| arg.starts_with("--script=")));

        opts.trickplay = Some(TrickplayInfo::default());
        let with = mpv_arguments(
            "video",
            "socket",
            "auth",
            &opts,
            Some(Path::new("/tmp/jellyfin-trickplay")),
            true,
        );
        assert!(with
            .iter()
            .any(|arg| arg == "--script=/tmp/jellyfin-trickplay/thumbfast.lua"));
    }

    #[cfg(unix)]
    #[test]
    fn create_private_dir_sets_0700_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("plenka-perm-test-{}-{unique}", std::process::id()));
        create_private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode, 0o700);
    }

    #[tokio::test]
    async fn playback_resources_raii_cleanup_removes_files_and_kills_child_on_drop() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let fallback_dir =
            std::env::temp_dir().join(format!("plenka-raii-test-{}-{unique}", std::process::id()));
        create_private_dir(&fallback_dir).unwrap();
        let socket_path = fallback_dir.join("mpv.sock");
        let playlist_path = fallback_dir.join("after.m3u8");
        let trickplay_dir = fallback_dir.join("trickplay");
        create_private_dir(&trickplay_dir).unwrap();
        std::fs::write(&socket_path, b"").unwrap();
        std::fs::write(&playlist_path, b"#EXTM3U\n").unwrap();
        std::fs::write(trickplay_dir.join("thumbfast.lua"), b"-- test").unwrap();

        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id().unwrap();

        {
            let mut resources = PlaybackResources::new(
                socket_path.clone(),
                vec![(playlist_path.clone(), false)],
                Some(trickplay_dir.clone()),
                Some(fallback_dir.clone()),
            );
            resources.set_child(child);
            assert!(socket_path.exists());
            assert!(playlist_path.exists());
            assert!(trickplay_dir.exists());
            assert!(fallback_dir.exists());
        }

        assert!(!socket_path.exists());
        assert!(!playlist_path.exists());
        assert!(!trickplay_dir.exists());
        assert!(!fallback_dir.exists());

        #[cfg(target_os = "linux")]
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let status = unsafe { libc::kill(pid as libc::pid_t, 0) };
            assert_eq!(status, -1);
        }
    }

    #[tokio::test]
    async fn wait_for_socket_fails_fast_when_child_exits_immediately() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let missing_socket = std::env::temp_dir().join(format!(
            "plenka-missing-{}-{unique}.sock",
            std::process::id()
        ));
        let mut child = Command::new("sh").args(["-c", "exit 1"]).spawn().unwrap();
        let start = std::time::Instant::now();
        let result = wait_for_socket(&missing_socket, &mut child).await;
        assert!(result.is_err());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "wait_for_socket took {:?} instead of failing fast",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn wait_for_socket_attaches_quickly_once_socket_appears() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("plenka-fast-{}-{unique}.sock", std::process::id()));
        let mut child = Command::new("sleep").arg("10").spawn().unwrap();
        let bind_path = path.clone();
        let (bound_tx, bound_rx) = tokio::sync::oneshot::channel();
        let binder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            let listener = tokio::net::UnixListener::bind(&bind_path).unwrap();
            let _ = bound_tx.send(std::time::Instant::now());
            let _ = listener.accept().await;
        });

        let stream = wait_for_socket(&path, &mut child).await.unwrap();
        let delay = std::time::Instant::now().saturating_duration_since(bound_rx.await.unwrap());
        drop(stream);
        let _ = child.kill().await;
        let _ = child.wait().await;
        let _ = binder.await;
        let _ = std::fs::remove_file(&path);
        assert!(delay < Duration::from_millis(25), "attached in {delay:?}");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn trickplay_memfds_are_inherited_only_when_configured_for_mpv() {
        use std::os::fd::AsRawFd;

        let buffers = crate::playback::trickplay::create_trickplay_buffers()
            .unwrap()
            .unwrap();
        let fds = buffers.raw_fds();

        // Normal subprocess must NOT inherit the memfds.
        let unconfigured = Command::new("sh")
            .args([
                "-c",
                &format!(
                    "test ! -e /proc/self/fd/{} && test ! -e /proc/self/fd/{}",
                    fds[0], fds[1]
                ),
            ])
            .status()
            .await
            .unwrap();
        assert!(
            unconfigured.success(),
            "unrelated subprocess inherited memfd"
        );

        // Subprocess configured with pre_exec FD_CLOEXEC clearing DOES inherit them.
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            &format!(
                "test -e /proc/self/fd/{} && test -e /proc/self/fd/{}",
                fds[0], fds[1]
            ),
        ]);
        unsafe {
            cmd.pre_exec(move || {
                for fd in fds {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    if flags < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let configured = cmd.status().await.unwrap();
        assert!(
            configured.success(),
            "configured child did not inherit memfd"
        );
        // Verify parent descriptors still keep FD_CLOEXEC.
        for fd in [buffers.files[0].as_raw_fd(), buffers.files[1].as_raw_fd()] {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_ne!(flags & libc::FD_CLOEXEC, 0);
        }
    }
}
