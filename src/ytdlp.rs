//! Last-resort stream resolution through yt-dlp: age-restricted songs on accounts
//! without Premium (whose signed-in web streams need a PO token), or when the native
//! signed-in path in `webmusic` breaks. yt-dlp solves the URL challenges with Node or
//! Deno. The fork does not select runtimes from PATH: only integrity-checked
//! app-managed runtimes may run in the credential-bearing helper.
//!
//! yt-dlp is downloaded into the app's data folder on first use and refreshed
//! weekly; QuickJS likewise, when the managed Node is unavailable, and monthly. Both come
//! from their latest GitHub release and must match the SHA-256 its API gives. The signed-in session is passed as a Netscape cookies file that exists
//! only for the duration of the call.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use serde_json::Value;
use sha2::{Digest, Sha256};

#[cfg(windows)]
const BIN: &str = "yt-dlp.exe";
#[cfg(not(windows))]
const BIN: &str = "yt-dlp";
#[cfg(all(windows, not(target_arch = "aarch64")))]
const ASSET: &str = "yt-dlp.exe";
#[cfg(all(windows, target_arch = "aarch64"))]
const ASSET: &str = "yt-dlp_arm64.exe";
#[cfg(target_os = "macos")]
const ASSET: &str = "yt-dlp_macos";
#[cfg(all(unix, not(target_os = "macos")))]
const ASSET: &str = "yt-dlp_linux";

const REPO: &str = "yt-dlp/yt-dlp";

const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// QuickJS-ng's interpreter, for yt-dlp to solve the challenges with when there's no Node
/// or Deno. No build for Windows on Arm: the x64 one runs there.
#[cfg(windows)]
const QJS: &str = "qjs.exe";
#[cfg(not(windows))]
const QJS: &str = "qjs";
#[cfg(all(windows, target_arch = "x86"))]
const QJS_ASSET: &str = "qjs-windows-x86.exe";
#[cfg(all(windows, not(target_arch = "x86")))]
const QJS_ASSET: &str = "qjs-windows-x86_64.exe";
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const QJS_ASSET: &str = "qjs-darwin-arm64";
#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
const QJS_ASSET: &str = "qjs-darwin-x86_64";
#[cfg(all(unix, not(target_os = "macos"), target_arch = "aarch64"))]
const QJS_ASSET: &str = "qjs-linux-aarch64";
#[cfg(all(unix, not(target_os = "macos"), not(target_arch = "aarch64")))]
const QJS_ASSET: &str = "qjs-linux-x86_64";

const QJS_REPO: &str = "quickjs-ng/quickjs";

const QJS_MAX_AGE: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    File,
    SafariHls,
}

pub struct Stream {
    pub url: String,
    pub size: u64,
    pub duration_ms: u64,
    pub user_agent: String,
    /// youtube.com cookies yt-dlp saved changed, as `Set-Cookie` lines.
    pub replaced: Vec<String>,
}

/// Path to an up-to-date `name` in the data folder, downloading `asset` from the latest
/// release of GitHub's `repo` if it's missing or older than `max_age`. When a newer one
/// can't be fetched, the one there goes on being used, and the next song tries again.
async fn ensure(http: &reqwest::Client, data_dir: &Path, name: &str, repo: &str, asset: &str, max_age: Duration) -> anyhow::Result<PathBuf> {
    let bin = data_dir.join(name);
    let fresh = std::fs::metadata(&bin)
        .and_then(|m| m.modified())
        .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < max_age);
    if fresh && crate::vault::verified_binary(&bin) {
        return Ok(bin);
    }
    match fetch(http, &bin, repo, asset).await {
        Err(_) if crate::vault::verified_binary(&bin) => log::warn!("could not refresh {name}; retaining verified executable"),
        r => r?,
    }
    anyhow::ensure!(crate::vault::verified_binary(&bin), "cached executable failed integrity verification");
    Ok(bin)
}

/// Downloads `asset` from `repo`'s latest release to `bin`, checked against the SHA-256
/// GitHub's API gives for it: it's a program this app runs, with the session's cookies.
async fn fetch(http: &reqwest::Client, bin: &Path, repo: &str, asset: &str) -> anyhow::Result<()> {
    let get = |url: String, secs: u64| async move { http.get(url).timeout(Duration::from_secs(secs)).send().await?.error_for_status() };
    let release: Value = crate::update::github_api(http, &format!("https://api.github.com/repos/{repo}/releases/latest")).await?.json().await?;
    let (url, want) = download_of(&release, asset).ok_or_else(|| anyhow::anyhow!("{repo}'s latest release has no {asset} with a SHA-256"))?;
    log::info!("downloading {asset}");
    let bytes = get(url, 120).await?.bytes().await?;
    let got = format!("{:x}", Sha256::digest(&bytes));
    anyhow::ensure!(got == want, "{asset}'s SHA-256 is {got}, not {want}");
    let tmp = bin.with_extension("part");
    std::fs::write(&tmp, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::rename(&tmp, bin)?;
    crate::vault::remember_binary(bin, &bytes)?;
    Ok(())
}

/// Where a release has `asset`, and its SHA-256.
fn download_of(release: &Value, asset: &str) -> Option<(String, String)> {
    let a = release["assets"].as_array()?.iter().find(|a| a["name"] == asset)?;
    Some((a["browser_download_url"].as_str()?.to_owned(), crate::update::asset_sha256(a)?))
}

/// Create a directory with an explicit, protected ACL before any sensitive data is written.
#[cfg(windows)]
fn private_directory(path: &Path) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::{GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::{PCWSTR, PWSTR};

    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe { let _ = CloseHandle(self.0); }
        }
    }
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?; }
    let token = Token(token);
    let mut needed = 0;
    unsafe { let _ = GetTokenInformation(token.0, TokenUser, None, 0, &mut needed); }
    anyhow::ensure!(needed as usize >= std::mem::size_of::<TOKEN_USER>(), "cannot determine Windows user");
    let mut storage = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
    unsafe { GetTokenInformation(token.0, TokenUser, Some(storage.as_mut_ptr().cast()), needed, &mut needed)?; }
    let mut sid = PWSTR::null();
    unsafe { ConvertSidToStringSidW((*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid)?; }
    let user = unsafe { sid.to_string() };
    unsafe { let _ = LocalFree(Some(HLOCAL(sid.0.cast()))); }
    let user = user?;
    // No inherited grants from the parent. Child files inherit only these two grants.
    let descriptor = PrivateAcl::from_sddl(&format!("D:P(A;OICI;FA;;;{user})(A;OICI;FA;;;SY)"))?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe { CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&attrs))?; }
    // Reject filesystems that cannot expose an ACL, and confirm the installed DACL.
    if let Err(e) = verify_private_directory(path, &descriptor) {
        let _ = std::fs::remove_dir(path);
        return Err(e);
    }
    Ok(())
}

/// Own a descriptor allocated by Windows' SDDL parser.
#[cfg(windows)]
struct PrivateAcl(windows::Win32::Security::PSECURITY_DESCRIPTOR);

#[cfg(windows)]
impl PrivateAcl {
    fn from_sddl(sddl: &str) -> anyhow::Result<Self> {
        use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
        use windows::Win32::Security::PSECURITY_DESCRIPTOR;
        use windows::core::PCWSTR;
        let wide: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(wide.as_ptr()), 1, &mut descriptor, None)?; }
        Ok(Self(descriptor))
    }
}

#[cfg(windows)]
impl Drop for PrivateAcl {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{HLOCAL, LocalFree};
        unsafe { let _ = LocalFree(Some(HLOCAL(self.0.0))); }
    }
}

/// Compare the binary ACEs, not the SDDL spelling: Windows may reorder entries,
/// abbreviate SIDs or represent the same access mask differently.
#[cfg(windows)]
fn private_acl_entries(descriptor: windows::Win32::Security::PSECURITY_DESCRIPTOR) -> anyhow::Result<Vec<Vec<u8>>> {
    use windows::Win32::Security::{ACE_HEADER, ACL, GetAce, GetSecurityDescriptorControl, GetSecurityDescriptorDacl, SE_DACL_PROTECTED};
    use windows::core::BOOL;
    let mut control = Default::default();
    let mut revision = 0;
    unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision)?; }
    anyhow::ensure!(control & SE_DACL_PROTECTED.0 == SE_DACL_PROTECTED.0, "directory ACL is not protected");
    let mut present = BOOL::default();
    let mut defaulted = BOOL::default();
    let mut acl: *mut ACL = std::ptr::null_mut();
    unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)?; }
    anyhow::ensure!(present.as_bool() && !acl.is_null(), "directory ACL missing or null");
    // Both descriptors are obtained from Windows, and GetAce supplies the address
    // of each entry inside the ACL. Check the entry's bounds before copying it.
    let acl_ref = unsafe { &*acl };
    anyhow::ensure!(acl_ref.AceCount == 2, "directory ACL must contain exactly two grants");
    let base = acl as usize;
    let end = base.checked_add(acl_ref.AclSize as usize).ok_or_else(|| anyhow::anyhow!("invalid ACL size"))?;
    let mut entries = Vec::with_capacity(2);
    for index in 0..u32::from(acl_ref.AceCount) {
        let mut entry = std::ptr::null_mut();
        unsafe { GetAce(acl, index, &mut entry)?; }
        let address = entry as usize;
        anyhow::ensure!(address >= base + std::mem::size_of::<ACL>()
            && address.checked_add(std::mem::size_of::<ACE_HEADER>()).is_some_and(|n| n <= end),
            "invalid ACL entry");
        let header = unsafe { &*entry.cast::<ACE_HEADER>() };
        let size = usize::from(header.AceSize);
        anyhow::ensure!(size >= std::mem::size_of::<ACE_HEADER>()
            && address.checked_add(size).is_some_and(|n| n <= end), "invalid ACL entry size");
        entries.push(unsafe { std::slice::from_raw_parts(entry.cast::<u8>(), size) }.to_vec());
    }
    entries.sort_unstable();
    Ok(entries)
}

#[cfg(windows)]
fn verify_private_directory(path: &Path, expected: &PrivateAcl) -> anyhow::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Security::{DACL_SECURITY_INFORMATION, GetFileSecurityW, PSECURITY_DESCRIPTOR};
    use windows::core::PCWSTR;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut needed = 0;
    unsafe { let _ = GetFileSecurityW(PCWSTR(wide.as_ptr()), DACL_SECURITY_INFORMATION.0, None, 0, &mut needed); }
    anyhow::ensure!(needed > 0, "filesystem does not expose a directory ACL");
    let mut storage = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
    let descriptor = PSECURITY_DESCRIPTOR(storage.as_mut_ptr().cast());
    unsafe { GetFileSecurityW(PCWSTR(wide.as_ptr()), DACL_SECURITY_INFORMATION.0, Some(descriptor), needed, &mut needed).ok()?; }
    anyhow::ensure!(private_acl_entries(descriptor)? == private_acl_entries(expected.0)?,
        "directory ACL does not match the private policy");
    Ok(())
}

#[cfg(unix)]
fn private_directory(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

struct PrivateCookieDir(PathBuf);

impl PrivateCookieDir {
    fn new(data_dir: &Path) -> anyhow::Result<Self> {
        let dir = std::path::absolute(data_dir)?.join(format!("cookie-private-{}", uuid::Uuid::new_v4()));
        private_directory(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for PrivateCookieDir {
    fn drop(&mut self) {
        if std::fs::remove_dir_all(&self.0).is_err() {
            log::warn!("temporary credential directory cleanup incomplete");
        }
    }
}

/// Cookie files a crash left behind, with the session in them: nothing's using them at launch.
pub fn remove_leftover_cookies(data_dir: &Path) {
    let Ok(files) = std::fs::read_dir(data_dir) else { return };
    for f in files.flatten() {
        let name = f.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("cookies-") && name.ends_with(".txt") {
            if std::fs::remove_file(f.path()).is_err() {
                log::warn!("legacy temporary credential cleanup incomplete");
            }
        } else if name.strip_prefix("cookie-private-").is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            && std::fs::remove_dir_all(f.path()).is_err()
        {
            log::warn!("temporary credential directory cleanup incomplete");
        }
    }
}

/// Start with only the environment needed by the helper. In particular, do not
/// pass API tokens, Python/Node injection variables, or TLS key-log settings.
fn helper_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear();
    for key in ["SystemRoot", "WINDIR", "SystemDrive", "TEMP", "TMP", "TMPDIR", "HOME", "USERPROFILE", "LOCALAPPDATA", "APPDATA", "LANG", "LC_ALL"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    // Preserve explicitly selected system proxy behaviour, not arbitrary environment.
    if matches!(crate::proxy::active(), crate::proxy::Setting::System) {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
    }
    cmd.env("YTDLP_NO_PLUGINS", "1");
    cmd
}

pub async fn resolve(http: &reqwest::Client, data_dir: &Path, cookie: &str, video_id: &str, format: Format) -> anyhow::Result<Stream> {
    let data_dir = std::path::absolute(data_dir)?;
    let bin = ensure(http, &data_dir, BIN, REPO, ASSET, MAX_AGE).await?;
    // Only use a managed runtime whose bytes have been checked. Do not search PATH.
    let (kind, runtime) = if let Some(node) = crate::node::installed(http, &data_dir) {
        ("node", node)
    } else {
        crate::node::fetch_later(http, &data_dir);
        let qjs = ensure(http, &data_dir, QJS, QJS_REPO, QJS_ASSET, QJS_MAX_AGE).await
            .map_err(|_| anyhow::anyhow!("verified media helper runtime unavailable"))?;
        ("quickjs", qjs)
    };
    let (cookie, video_id) = (cookie.to_owned(), video_id.to_owned());
    let mut s = tokio::task::spawn_blocking(move || run(&bin, kind, &runtime, &data_dir, &video_id, &cookie, format)).await??;
    // The range downloader needs the exact size; yt-dlp sometimes only estimates it.
    if format == Format::File && s.size == 0 {
        // Errors leave the URL out: it carries the client's IP address and signatures (logs).
        let head = http.head(&s.url).header("User-Agent", &s.user_agent).send().await.and_then(reqwest::Response::error_for_status).map_err(reqwest::Error::without_url)?;
        // Not `content_length()`: for a HEAD response that reports the empty body.
        let len = head.headers().get(reqwest::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        s.size = len.filter(|&n| n > 0).ok_or_else(|| anyhow::anyhow!("unknown stream size"))?;
    }
    Ok(s)
}

/// Refuse to create a cookie file unless both helper binaries are still verified.
fn run(bin: &Path, kind: &str, runtime: &Path, data_dir: &Path, video_id: &str, cookie: &str, format: Format) -> anyhow::Result<Stream> {
    anyhow::ensure!(bin.is_absolute() && runtime.is_absolute(), "media helper path is not absolute");
    anyhow::ensure!(crate::vault::verified_binary(bin) && crate::vault::verified_binary(runtime), "media helper integrity verification failed");
    // The protected directory exists before any sensitive bytes are written.
    let private = PrivateCookieDir::new(data_dir)?;
    let jar = private.0.join("cookies.txt");
    let mut txt = String::from("# Netscape HTTP Cookie File\n");
    for kv in cookie.split(';') {
        if let Some((k, v)) = kv.trim().split_once('=') {
            txt.push_str(&format!(".youtube.com\tTRUE\t/\tTRUE\t2147483647\t{k}\t{v}\n"));
        }
    }
    // Never overwrite a pre-existing file or follow a symlink at this path.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&jar)?;
    std::io::Write::write_all(&mut file, txt.as_bytes())?;
    drop(file);

    let mut cmd = helper_command(bin);
    cmd.current_dir(&private.0);
    let selector = match format {
        // A video with dubbed audio has no plain "140" (it's 140-0, 140-1, …), and
        // `bestaudio` puts its original track first.
        Format::File => "140/bestaudio[ext=m4a]".to_owned(),
        Format::SafariHls => {
            cmd.args(["--extractor-args", "youtube:player_client=web_safari"]);
            // The smallest video rendition with AAC-LC. Lower ones use HE-AAC. `worst` would
            // also take the least wanted language, a dub: the original track (10) or the
            // default one (5) first.
            let hls = "worst[protocol^=m3u8][acodec=mp4a.40.2]";
            format!("{hls}[language_preference>=10]/{hls}[language_preference>0]/{hls}")
        }
    };
    // No colours, even if its own config asks for them: `warnings` reads its stderr.
    cmd.args(["--ignore-config", "--no-plugin-dirs", "--no-js-runtimes", "--no-playlist", "--no-cache-dir", "--color", "never", "-f", &selector, "-j", "--cookies"])
        .arg(&jar)
        .arg("--js-runtimes")
        .arg(format!("{kind}:{}", runtime.display()))
        .args(crate::proxy::ytdlp_args())
        .arg(format!("https://music.youtube.com/watch?v={video_id}"));
    crate::proxy::ytdlp_env(&mut cmd);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    // Its own process group, so the whole tree (the onefile binary unpacks into a child,
    // plus Node) can be ended together.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    // A stuck run (yt-dlp or its Node child hung on the network) would leave the song
    // buffering for good: give it a minute and a half, then end its process tree.
    let child = cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn()?;
    let (pid, done) = (child.id(), std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let watch = done.clone();
    std::thread::spawn(move || {
        for _ in 0..90 {
            std::thread::sleep(Duration::from_secs(1));
            if watch.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
        }
        log::warn!("yt-dlp took too long; stopping it");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut kill = Command::new("taskkill");
            kill.args(["/PID", &pid.to_string(), "/T", "/F"]).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            kill.creation_flags(0x0800_0000);
            let _ = kill.status();
        }
        // The process group it leads (see `process_group` above).
        #[cfg(unix)]
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    });
    let out = child.wait_with_output();
    done.store(true, std::sync::atomic::Ordering::Relaxed);
    let out = out?;
    let err = String::from_utf8_lossy(&out.stderr);
    // What yt-dlp warns about goes in the log: a sign-in it doesn't accept is only a
    // warning, and then it carries on signed out, so a song of the account's own then
    // reads as unavailable (#455).
    for w in warnings(&err) {
        log::info!("yt-dlp: {w}");
    }
    if !out.status.success() {
        let line = error(&err);
        if line.contains("Requested format is not available") {
            anyhow::bail!("requested audio format is unavailable");
        }
        anyhow::bail!("yt-dlp failed (external diagnostics redacted)");
    }
    let v: Value = serde_json::from_slice(&out.stdout)?;
    // yt-dlp writes the cookies back, with any Google replaced while it ran.
    let replaced = std::fs::read_to_string(&jar)
        .unwrap_or_default()
        .lines()
        // HttpOnly cookies (the session ones) may be written as `#HttpOnly_.youtube.com…`.
        .map(|l| l.strip_prefix("#HttpOnly_").unwrap_or(l))
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            (f.len() >= 7 && f[0].trim_start_matches('.').eq_ignore_ascii_case("youtube.com")).then(|| format!("{}={}; Domain=.youtube.com", f[5], f[6]))
        })
        .collect();
    Ok(Stream {
        replaced,
        url: v["url"].as_str().ok_or_else(|| anyhow::anyhow!("yt-dlp returned no URL"))?.to_owned(),
        size: v["filesize"].as_u64().unwrap_or(0),
        duration_ms: v["duration"].as_f64().map_or(0, |d| (d * 1000.0) as u64),
        user_agent: v["http_headers"]["User-Agent"].as_str().unwrap_or_default().to_owned(),
    })
}

/// yt-dlp's last error line in its stderr, without its "ERROR: " prefix. Only its own:
/// a warning can quote a secret, "ERROR" and all.
fn error(stderr: &str) -> &str {
    stderr.lines().rev().find_map(|l| l.strip_prefix("ERROR: ")).unwrap_or("yt-dlp failed")
}

/// What yt-dlp warns about a song not playing, in its words. A warning is logged as the
/// one of these it has, never as itself: any of them can quote a secret from its config
/// or the cookie file (a skipped cookie line, a po_token, a .netrc password).
const TOLD: [&str; 11] = [
    "The provided YouTube account cookies are no longer valid",
    "Login with password is not supported",
    "No supported JavaScript runtime could be found",
    "n challenge solving failed",
    "Signature solving failed",
    "require a GVS PO Token which was not provided",
    "Unable to fetch GVS PO Token",
    "but missing Data Sync ID for account",
    "formats have been skipped as they are DRM protected",
    "formats have been skipped as they are missing a URL",
    "formats are possibly damaged",
];

/// For each warning in what yt-dlp wrote to stderr, the `TOLD` it has, then how many
/// others there were.
fn warnings(stderr: &str) -> Vec<String> {
    let all = stderr.lines().filter_map(|l| l.strip_prefix("WARNING: "));
    let (mut out, mut others) = (Vec::new(), 0);
    for w in all {
        match TOLD.iter().find(|t| w.contains(*t)) {
            Some(t) => out.push(format!("…{t}…")),
            None => others += 1,
        }
    }
    if others > 0 {
        out.push(format!("{others} other warning(s), not shown: they can quote a secret"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_environment_only_has_explicit_allowlisted_keys() {
        let cmd = helper_command(Path::new("fixture"));
        let keys: Vec<String> = cmd.get_envs().map(|(k, _)| k.to_string_lossy().to_ascii_uppercase()).collect();
        assert!(keys.iter().any(|k| k == "YTDLP_NO_PLUGINS"));
        for key in ["PATH", "NODE_OPTIONS", "PYTHONPATH", "SSLKEYLOGFILE", "GITHUB_TOKEN", "AWS_SECRET_ACCESS_KEY"] {
            assert!(!keys.iter().any(|k| k == key));
        }
    }

    #[cfg(windows)]
    #[test]
    fn private_acl_comparison_uses_binary_entries() {
        let expected = PrivateAcl::from_sddl("D:P(A;OICI;FA;;;S-1-5-18)(A;OICI;FA;;;S-1-5-19)").unwrap();
        let same = PrivateAcl::from_sddl("D:P(A;CIOI;0x1f01ff;;;LS)(A;CIOI;FA;;;SY)").unwrap();
        let wanted = private_acl_entries(expected.0).unwrap();
        assert_eq!(private_acl_entries(same.0).unwrap(), wanted);
        let other = PrivateAcl::from_sddl("D:P(A;OICI;FA;;;WD)(A;OICI;FA;;;SY)").unwrap();
        assert_ne!(private_acl_entries(other.0).unwrap(), wanted);
        let less = PrivateAcl::from_sddl("D:P(A;OICI;FR;;;LS)(A;OICI;FA;;;SY)").unwrap();
        assert_ne!(private_acl_entries(less.0).unwrap(), wanted);
        let extra = PrivateAcl::from_sddl("D:P(A;OICI;FA;;;LS)(A;OICI;FA;;;SY)(A;OICI;FR;;;WD)").unwrap();
        assert!(private_acl_entries(extra.0).is_err());
        let unprotected = PrivateAcl::from_sddl("D:(A;OICI;FA;;;LS)(A;OICI;FA;;;SY)").unwrap();
        assert!(private_acl_entries(unprotected.0).is_err());
    }

    #[test]
    fn private_cookie_directory_is_unique_and_cleaned_up() {
        let root = std::env::temp_dir().join(format!("ytm-fork-private-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let first = PrivateCookieDir::new(&root).unwrap();
        let second = PrivateCookieDir::new(&root).unwrap();
        assert_ne!(first.0, second.0);
        let path = first.0.clone();
        std::fs::write(path.join("fixture.txt"), b"synthetic test data").unwrap();
        drop(first);
        assert!(!path.exists());
        drop(second);
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn its_warnings_are_picked_out_of_stderr() {
        let stderr = "[youtube] Extracting URL\nWARNING: [youtube] The provided YouTube account cookies are no longer valid.\nERROR: [youtube] x: Video unavailable\n";
        assert_eq!(warnings(stderr), ["…The provided YouTube account cookies are no longer valid…"]);
        assert!(warnings("").is_empty());
        let challenge = "WARNING: [youtube] abc: n challenge solving failed: Some formats may be missing. Ensure you have a supported JavaScript runtime\n";
        assert_eq!(warnings(challenge), ["…n challenge solving failed…"]);
        // A value that quotes one is logged as that, and no more.
        let netrc = "WARNING: [youtube] parsing .netrc: bad follower token 'n challenge solving failed secret' (/home/u/.netrc, line 3)\n";
        assert_eq!(warnings(netrc), ["…n challenge solving failed…"]);
        // What can quote a secret is only counted: a skipped cookie line, a po_token,
        // a .netrc password, a storyboard's signature, and a value's second line.
        let secrets = concat!(
            "WARNING: skipping cookie file entry due to invalid length 8: '.youtube.com\\tTRUE\\t/\\tTRUE\\t0\\tSAPISID\\tsecret\\n'\n",
            "WARNING: [youtube] Invalid po_token configuration format. Expected \"CLIENT.CONTEXT+PO_TOKEN\", got \"x=\"&pot=secret\"\n",
            "secret\"\n",
            "WARNING: [youtube] parsing .netrc: bad follower token 'pa\\'!ss\"secret' (/home/u/.netrc, line 3)\n",
            "WARNING: [youtube] Malformed storyboard 1: 48#27#100#10#10#0#default#rs$secret\n",
        );
        assert_eq!(warnings(secrets), ["4 other warning(s), not shown: they can quote a secret"]);
        // The error is its own line, not a warning that quotes "ERROR".
        assert_eq!(error(stderr), "[youtube] x: Video unavailable");
        assert_eq!(error("WARNING: parsing .netrc: bad follower token 'ERROR secret'\n"), "yt-dlp failed");
    }

    #[test]
    fn a_release_says_where_its_asset_is_and_its_hash() {
        let release = serde_json::json!({ "assets": [
            { "name": "yt-dlp", "browser_download_url": "https://example.com/yt-dlp", "digest": "sha256:11" },
            { "name": "yt-dlp_linux", "browser_download_url": "https://example.com/yt-dlp_linux", "digest": "sha256:AB12" },
            { "name": "yt-dlp_macos", "browser_download_url": "https://example.com/yt-dlp_macos", "digest": null },
        ] });
        assert_eq!(download_of(&release, "yt-dlp_linux"), Some(("https://example.com/yt-dlp_linux".to_owned(), "ab12".to_owned())));
        // Without a hash to check it against, it isn't downloaded.
        assert_eq!(download_of(&release, "yt-dlp_macos"), None);
        assert_eq!(download_of(&release, "yt-dlp.exe"), None);
    }

    /// The real downloads, into an empty folder: both land there, checked, and run.
    /// `cargo test -- --ignored ytdlp_and_quickjs_fetch --nocapture`
    #[test]
    #[ignore]
    fn ytdlp_and_quickjs_fetch() {
        let dir = std::env::temp_dir().join("ytm-rs-ytdlp-fetch-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let http = reqwest::Client::builder().user_agent("ytm-rs").build().unwrap();
            for (name, repo, asset, flag) in [(BIN, REPO, ASSET, "--version"), (QJS, QJS_REPO, QJS_ASSET, "--help")] {
                let bin = ensure(&http, &dir, name, repo, asset, MAX_AGE).await.unwrap();
                let out = std::process::Command::new(&bin).arg(flag).output().unwrap();
                println!("{name}: {}", String::from_utf8_lossy(&out.stdout).lines().next().unwrap_or_default());
                assert!(!out.stdout.is_empty(), "{name} didn't run");
            }
        });
        let _ = std::fs::remove_dir_all(&dir);
    }
}
