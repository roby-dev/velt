use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/roby-dev/velt/releases/latest";
pub const RELEASES_PAGE_URL: &str = "https://github.com/roby-dev/velt/releases/latest";

const TRUSTED_RELEASE_TAG_PREFIX: &str = "https://github.com/roby-dev/velt/releases/tag/";
const TRUSTED_DOWNLOAD_PREFIX: &str = "https://github.com/roby-dev/velt/releases/download/";
const MIN_BINARY_BYTES: u64 = 200_000;
/// Release asset (published by release.yml) listing the SHA-256 of every other asset.
const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub html_url: String,
    pub download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    UpToDate,
    Available(ReleaseInfo),
    Downloading(String),
    ReadyToRestart { version: String, exe_path: PathBuf },
    Error { message: String, from_install: bool },
}


impl UpdateStatus {
    pub fn shows_header_pill(&self) -> bool {
        matches!(
            self,
            Self::Available(_)
                | Self::Downloading(_)
                | Self::ReadyToRestart { .. }
                | Self::Error {
                    from_install: true,
                    ..
                }
        )
    }
}

/// Parses a semantic version like `"v0.7.0"` or `"0.8.1-beta"` into `(major, minor, patch)`.
pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some((major, minor, patch))
}

/// Returns `true` when `latest` is strictly newer than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Validates a GitHub release tag so it cannot contain path traversal, separators, or URL syntax.
pub fn is_safe_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.contains("..")
        && tag.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Validates that a download URL matches the exact official GitHub release asset path shape:
/// `https://github.com/roby-dev/velt/releases/download/<safe_tag>/<asset_name>`.
pub fn is_trusted_download_url(url: &str, asset_name: &str) -> bool {
    let Some(rest) = url.strip_prefix(TRUSTED_DOWNLOAD_PREFIX) else {
        return false;
    };
    let mut parts = rest.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(tag_seg), Some(file_seg), None) => {
            is_safe_release_tag(tag_seg) && file_seg == asset_name
        }
        _ => false,
    }
}

fn is_trusted_release_tag_url(url: &str) -> bool {
    url.strip_prefix(TRUSTED_RELEASE_TAG_PREFIX)
        .is_some_and(is_safe_release_tag)
}

pub fn platform_asset_name() -> Option<&'static str> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("velt-windows-x64.exe")
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some("velt-macos-arm64")
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    )))]
    {
        None
    }
}

/// Extracts a JSON string value for `"key": "value"` without external JSON dependencies.
/// Skips occurrences where `"key"` is not followed by `:` and a JSON string value.
fn extract_json_string_after(haystack: &str, key: &str) -> Option<(String, usize)> {
    let needle = format!("\"{key}\"");
    let mut cursor = 0;
    while cursor < haystack.len() {
        let rel_pos = haystack[cursor..].find(&needle)?;
        let key_end = cursor + rel_pos + needle.len();
        let rest = &haystack[key_end..];
        let after_key = rest.trim_start();
        if !after_key.starts_with(':') {
            cursor = key_end;
            continue;
        }
        let colon_offset = key_end + (rest.len() - after_key.len()) + 1;
        let after_colon_raw = &haystack[colon_offset..];
        let after_colon = after_colon_raw.trim_start();
        if !after_colon.starts_with('"') {
            cursor = colon_offset;
            continue;
        }
        let quote_start = colon_offset + (after_colon_raw.len() - after_colon.len());
        let mut out = String::new();
        let mut chars = haystack[quote_start + 1..].char_indices();
        while let Some((idx, ch)) = chars.next() {
            if ch == '\\' {
                if let Some((_, next)) = chars.next() {
                    out.push(match next {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        other => other,
                    });
                }
                continue;
            }
            if ch == '"' {
                let consumed = quote_start + 1 + idx + 1;
                return Some((out, consumed));
            }
            out.push(ch);
        }
        return None;
    }
    None
}

/// Parses GitHub `/releases/latest` JSON payload for tag, release page URL, and platform asset URL.
pub fn parse_github_release_json(json: &str, asset_name: &str) -> Option<ReleaseInfo> {
    let (tag, _) = extract_json_string_after(json, "tag_name")?;
    if !is_safe_release_tag(&tag) {
        return None;
    }
    let version = tag.trim().trim_start_matches(['v', 'V']).to_string();
    parse_semver(&version)?;

    // Prefer the official release html_url, falling back to canonical URL.
    let mut html_url = format!("{TRUSTED_RELEASE_TAG_PREFIX}{tag}");
    let mut scan = json;
    while let Some((val, consumed)) = extract_json_string_after(scan, "html_url") {
        if is_trusted_release_tag_url(&val) {
            html_url = val;
            break;
        }
        scan = &scan[consumed..];
    }

    // Search all browser_download_url entries for the current platform's trusted asset.
    let mut download_url = format!("{TRUSTED_DOWNLOAD_PREFIX}{tag}/{asset_name}");
    let mut scan = json;
    while let Some((val, consumed)) = extract_json_string_after(scan, "browser_download_url") {
        if is_trusted_download_url(&val, asset_name) {
            download_url = val;
            break;
        }
        scan = &scan[consumed..];
    }

    Some(ReleaseInfo {
        tag,
        version,
        html_url,
        download_url,
    })
}

fn hidden_command(program: &str) -> Command {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn curl_program() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "curl.exe"
    }
    #[cfg(not(target_os = "windows"))]
    {
        "curl"
    }
}

/// Queries GitHub Releases API in a blocking call (intended for a background thread).
/// Returns `Ok(Some(info))` if a newer version exists, `Ok(None)` if up to date.
pub fn check_latest_release() -> Result<Option<ReleaseInfo>, String> {
    let asset_name = platform_asset_name()
        .ok_or_else(|| "auto-update is not supported on this architecture".to_string())?;

    let output = hidden_command(curl_program())
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--globoff",
            "--max-time",
            "8",
            "-H",
            "User-Agent: velt",
            "-H",
            "Accept: application/vnd.github+json",
            "--",
            RELEASES_API_URL,
        ])
        .output()
        .map_err(|e| format!("failed to run curl: {e}"))?;

    if !output.status.success() {
        return Err(format!("update check HTTP error ({})", output.status));
    }

    let body = String::from_utf8_lossy(&output.stdout);
    let info = parse_github_release_json(&body, asset_name)
        .ok_or_else(|| "could not parse GitHub release metadata".to_string())?;

    if is_newer_version(CURRENT_VERSION, &info.version) {
        Ok(Some(info))
    } else {
        Ok(None)
    }
}

/// Verifies magic bytes of a downloaded executable to guard against HTML error pages.
pub fn validate_binary_header(bytes: &[u8]) -> bool {
    #[cfg(target_os = "windows")]
    {
        bytes.len() >= 2 && bytes[0] == b'M' && bytes[1] == b'Z'
    }
    #[cfg(target_os = "macos")]
    {
        if bytes.len() < 4 {
            return false;
        }
        let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
        matches!(
            magic,
            [0xCF, 0xFA, 0xED, 0xFE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCA, 0xFE, 0xBA, 0xBE]
                | [0xBE, 0xBA, 0xFE, 0xCA]
        )
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        bytes.len() >= 4 && &bytes[0..4] == b"\x7fELF"
    }
}

fn sibling_with_suffix(exe: &Path, suffix: &str) -> PathBuf {
    let mut os = exe.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Removes a leftover `<exe>.old` binary from a previous in-place update on Windows.
pub fn cleanup_old_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old = sibling_with_suffix(&exe, ".old");
        if old.exists() {
            let _ = fs::remove_file(old);
        }
        let staging = sibling_with_suffix(&exe, ".new");
        if staging.exists() {
            let _ = fs::remove_file(staging);
        }
    }
}

/// Reads only the first 8 bytes of a file to verify executable magic bytes with minimal RAM.
pub fn read_file_header(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("cannot verify download: {e}"))?;
    let mut buf = [0u8; 8];
    let n = file
        .read(&mut buf)
        .map_err(|e| format!("cannot verify download: {e}"))?;
    Ok(buf[..n].to_vec())
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Minimal streaming SHA-256 (FIPS 180-4); the updater avoids extra crates.
struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            block: [0; 64],
            block_len: 0,
            total_len: 0,
        }
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let b = &block[i * 4..i * 4 + 4];
            *word = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(v);
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        while !data.is_empty() {
            let take = (64 - self.block_len).min(data.len());
            self.block[self.block_len..self.block_len + take].copy_from_slice(&data[..take]);
            self.block_len += take;
            data = &data[take..];
            if self.block_len == 64 {
                Self::compress(&mut self.state, &self.block);
                self.block_len = 0;
            }
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.block_len != 56 {
            self.update(&[0]);
        }
        self.update(&bit_len.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Streams a file through SHA-256 and returns the lowercase hex digest.
fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("cannot checksum download: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot checksum download: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(to_hex(&hasher.finalize()))
}

/// Finds the expected SHA-256 for `asset_name` in a `sha256sum`-format body
/// (`<hex>  <name>` or `<hex> *<name>`, LF or CRLF). Returns it lowercased.
fn find_expected_checksum(body: &str, asset_name: &str) -> Result<String, String> {
    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        let Some((hash, rest)) = line.split_once(' ') else {
            continue;
        };
        let name = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('*'));
        if name != Some(asset_name) {
            continue;
        }
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("malformed checksum for {asset_name} in {CHECKSUMS_ASSET_NAME}"));
        }
        return Ok(hash.to_ascii_lowercase());
    }
    Err(format!("no checksum for {asset_name} in {CHECKSUMS_ASSET_NAME}"))
}

/// Fails unless the SHA-256 of `path` equals the checksum listed for `asset_name`.
fn verify_file_checksum(path: &Path, checksums_body: &str, asset_name: &str) -> Result<(), String> {
    let expected = find_expected_checksum(checksums_body, asset_name)?;
    let actual = sha256_file_hex(path)?;
    if actual != expected {
        return Err(format!(
            "checksum mismatch for downloaded update (expected {expected}, got {actual})"
        ));
    }
    Ok(())
}

/// Derives the `SHA256SUMS` URL of the same release from a trusted asset download URL.
fn checksums_url_for(download_url: &str, asset_name: &str) -> Option<String> {
    if !is_trusted_download_url(download_url, asset_name) {
        return None;
    }
    let base = download_url.strip_suffix(asset_name)?;
    let url = format!("{base}{CHECKSUMS_ASSET_NAME}");
    is_trusted_download_url(&url, CHECKSUMS_ASSET_NAME).then_some(url)
}

/// Downloads the release checksum file (small text) into memory.
fn fetch_checksums(url: &str) -> Result<String, String> {
    let output = hidden_command(curl_program())
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--globoff",
            "--max-time",
            "15",
            "-H",
            "User-Agent: velt",
            "--",
            url,
        ])
        .output()
        .map_err(|e| format!("checksum download failed to start: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "cannot download {CHECKSUMS_ASSET_NAME} ({}); update refused",
            output.status
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| format!("{CHECKSUMS_ASSET_NAME} is not valid text; update refused"))
}

struct StagingCleanupGuard(Option<PathBuf>);

impl StagingCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        if let Some(ref path) = self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// Downloads the release asset and replaces the current executable safely in place.
/// Returns `(version, target_exe_path)` captured before replacing the running binary.
pub fn download_and_install_update(info: &ReleaseInfo) -> Result<(String, PathBuf), String> {
    let asset_name = platform_asset_name()
        .ok_or_else(|| "auto-update is not supported on this architecture".to_string())?;
    if !is_trusted_download_url(&info.download_url, asset_name) {
        return Err("untrusted update download URL".to_string());
    }
    let checksums_url = checksums_url_for(&info.download_url, asset_name)
        .ok_or_else(|| "untrusted update checksum URL".to_string())?;
    let checksums_body = fetch_checksums(&checksums_url)?;
    let current_exe =
        std::env::current_exe().map_err(|e| format!("cannot locate current binary: {e}"))?;
    let staging = sibling_with_suffix(&current_exe, ".new");
    let _ = fs::remove_file(&staging);
    let mut staging_guard = StagingCleanupGuard::new(staging.clone());

    let staging_str = staging
        .to_str()
        .ok_or_else(|| "invalid executable path".to_string())?;

    let status = hidden_command(curl_program())
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--globoff",
            "--max-time",
            "90",
            "-H",
            "User-Agent: velt",
            "-o",
            staging_str,
            "--",
            &info.download_url,
        ])
        .status()
        .map_err(|e| format!("download failed to start: {e}"))?;

    if !status.success() {
        return Err(format!("download failed ({status})"));
    }

    let meta = fs::metadata(&staging).map_err(|e| format!("downloaded file missing: {e}"))?;
    if meta.len() < MIN_BINARY_BYTES {
        return Err("downloaded file is unexpectedly small".to_string());
    }

    let header = read_file_header(&staging)?;
    if !validate_binary_header(&header) {
        return Err("downloaded file is not a valid executable".to_string());
    }

    // Integrity gate: fail closed before the binary is swapped in.
    verify_file_checksum(&staging, &checksums_body, asset_name)?;

    #[cfg(target_os = "windows")]
    {
        let backup = sibling_with_suffix(&current_exe, ".old");
        let _ = fs::remove_file(&backup);
        fs::rename(&current_exe, &backup)
            .map_err(|e| format!("cannot replace running binary (permissions?): {e}"))?;
        if let Err(e) = fs::rename(&staging, &current_exe) {
            let _ = fs::rename(&backup, &current_exe);
            return Err(format!("failed to finalize update: {e}"));
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(&staging, perms)
            .map_err(|e| format!("failed to chmod new binary: {e}"))?;
        fs::rename(&staging, &current_exe)
            .map_err(|e| format!("failed to replace binary: {e}"))?;
    }

    staging_guard.disarm();
    Ok((info.version.clone(), current_exe))
}

/// Spawns the newly updated executable so the user seamlessly restarts into the new version.
pub fn relaunch_exe(exe: &Path, args: &[String]) -> Result<(), String> {
    Command::new(exe)
        .args(args)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to relaunch: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_semver_variants() {
        assert_eq!(parse_semver("0.7.0"), Some((0, 7, 0)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("V2.10.4-rc1"), Some((2, 10, 4)));
        assert_eq!(parse_semver("not-a-version"), None);
    }

    #[test]
    fn compares_versions_correctly() {
        assert!(is_newer_version("0.7.0", "0.7.1"));
        assert!(is_newer_version("0.7.0", "v0.8.0"));
        assert!(is_newer_version("0.7.0", "1.0.0"));
        assert!(!is_newer_version("0.7.0", "v0.7.0"));
        assert!(!is_newer_version("0.7.0", "0.6.9"));
    }

    #[test]
    fn parses_github_latest_release_payload() {
        let sample = r#"{
            "url": "https://api.github.com/repos/roby-dev/velt/releases/123",
            "html_url": "https://github.com/roby-dev/velt/releases/tag/v0.8.0",
            "tag_name": "v0.8.0",
            "assets": [
                {
                    "name": "velt-macos-arm64",
                    "browser_download_url": "https://github.com/roby-dev/velt/releases/download/v0.8.0/velt-macos-arm64"
                },
                {
                    "name": "velt-windows-x64.exe",
                    "browser_download_url": "https://github.com/roby-dev/velt/releases/download/v0.8.0/velt-windows-x64.exe"
                }
            ]
        }"#;

        let win = parse_github_release_json(sample, "velt-windows-x64.exe").unwrap();
        assert_eq!(win.tag, "v0.8.0");
        assert_eq!(win.version, "0.8.0");
        assert_eq!(
            win.html_url,
            "https://github.com/roby-dev/velt/releases/tag/v0.8.0"
        );
        assert!(win.download_url.ends_with("velt-windows-x64.exe"));

        let mac = parse_github_release_json(sample, "velt-macos-arm64").unwrap();
        assert!(mac.download_url.ends_with("velt-macos-arm64"));
    }

    #[test]
    fn rejects_html_as_binary_header() {
        assert!(!validate_binary_header(b"<!DOCTYPE html>"));
        #[cfg(target_os = "windows")]
        assert!(validate_binary_header(b"MZ\x90\x00"));
    }

    #[test]
    fn ignores_untrusted_download_url_host() {
        let sample = r#"{
            "tag_name": "v0.9.0",
            "html_url": "https://github.com/roby-dev/velt/releases/tag/v0.9.0",
            "assets": [
                {
                    "name": "velt-windows-x64.exe",
                    "browser_download_url": "https://evil.example.com/velt-windows-x64.exe"
                }
            ]
        }"#;
        let info = parse_github_release_json(sample, "velt-windows-x64.exe").unwrap();
        assert_eq!(
            info.download_url,
            "https://github.com/roby-dev/velt/releases/download/v0.9.0/velt-windows-x64.exe"
        );
    }

    #[test]
    fn header_pill_shows_for_install_error_only() {
        let install_err = UpdateStatus::Error {
            message: "network error".into(),
            from_install: true,
        };
        let check_err = UpdateStatus::Error {
            message: "offline".into(),
            from_install: false,
        };
        assert!(install_err.shows_header_pill());
        assert!(!check_err.shows_header_pill());
    }

    #[test]
    fn preserves_utf8_in_json_strings() {
        let payload = r#"{"tag_name": "v1.0.0", "name": "Versión rápida 🚀"}"#;
        let (name, _) = extract_json_string_after(payload, "name").unwrap();
        assert_eq!(name, "Versión rápida 🚀");
    }

    #[test]
    fn reads_file_header_prefix_only() {
        let path = std::env::temp_dir().join("velt_test_header.bin");
        fs::write(&path, b"MZ\x90\x00EXTRA_BYTES_HERE").unwrap();
        let hdr = read_file_header(&path).unwrap();
        let _ = fs::remove_file(&path);
        assert_eq!(&hdr[..4], b"MZ\x90\x00");
        assert!(hdr.len() <= 8);
    }

    #[test]
    fn rejects_traversal_query_and_spoofed_urls_and_tags() {
        assert!(!is_safe_release_tag("v9.0.0-x/../../evil"));
        assert!(!is_safe_release_tag("v1.0.0?foo=bar"));
        assert!(!is_safe_release_tag(".."));
        assert!(is_safe_release_tag("v0.8.0-rc.1"));

        let asset = "velt-windows-x64.exe";
        assert!(is_trusted_download_url(
            "https://github.com/roby-dev/velt/releases/download/v0.8.0/velt-windows-x64.exe",
            asset
        ));
        assert!(!is_trusted_download_url(
            "https://github.com/roby-dev/velt/releases/download/v1/../../../../attacker/evil/releases/download/v1/velt-windows-x64.exe",
            asset
        ));
        assert!(!is_trusted_download_url(
            "https://github.com/roby-dev/velt/releases/download/v1/evil?x=velt-windows-x64.exe",
            asset
        ));
        assert!(!is_trusted_download_url(
            "https://github.com/roby-dev/velt/releases/download/v1/evil-velt-windows-x64.exe",
            asset
        ));

        let evil_tag_json = r#"{
            "tag_name": "v9.0.0-x/../../../../attacker/evil/releases/download/v1",
            "html_url": "https://github.com/roby-dev/velt/releases/tag/v9.0.0",
            "assets": []
        }"#;
        assert!(parse_github_release_json(evil_tag_json, asset).is_none());
    }

    #[test]
    fn skips_non_string_json_key_occurrences() {
        let payload = r#"{"html_url": null, "nested": {"html_url": "https://github.com/roby-dev/velt/releases/tag/v0.8.0"}, "tag_name": "v0.8.0"}"#;
        let info = parse_github_release_json(payload, "velt-windows-x64.exe").unwrap();
        assert_eq!(
            info.html_url,
            "https://github.com/roby-dev/velt/releases/tag/v0.8.0"
        );
    }

    const ABC_SHA256: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn sha256_hex_of(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        to_hex(&h.finalize())
    }

    #[test]
    fn sha256_standard_vectors() {
        assert_eq!(
            sha256_hex_of(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(sha256_hex_of(b"abc"), ABC_SHA256);
        assert_eq!(
            sha256_hex_of(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let mut h = Sha256::new();
        let chunk = [b'a'; 1000];
        for _ in 0..1000 {
            h.update(&chunk);
        }
        assert_eq!(
            to_hex(&h.finalize()),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn sha256_streaming_split_matches_one_shot() {
        let mut h = Sha256::new();
        h.update(b"a");
        h.update(b"b");
        h.update(b"c");
        assert_eq!(to_hex(&h.finalize()), ABC_SHA256);
    }

    #[test]
    fn parses_checksum_line_for_asset() {
        let other = "0".repeat(64);
        let body = format!(
            "{other}  velt-windows-x64.exe\n{ABC_SHA256}  velt-macos-arm64\n{other}  Velt-macos-arm64.dmg\n"
        );
        assert_eq!(
            find_expected_checksum(&body, "velt-macos-arm64").unwrap(),
            ABC_SHA256
        );
        // Binary-mode marker and CRLF line endings.
        let body = format!("{other}  other\r\n{ABC_SHA256} *velt-macos-arm64\r\n");
        assert_eq!(
            find_expected_checksum(&body, "velt-macos-arm64").unwrap(),
            ABC_SHA256
        );
    }

    #[test]
    fn rejects_bad_checksum_files() {
        let asset = "velt-macos-arm64";
        assert!(find_expected_checksum("", asset).is_err());
        let other = "0".repeat(64);
        // No line for the asset (name must match exactly, not as a suffix).
        assert!(find_expected_checksum(&format!("{other}  evil-{asset}\n"), asset).is_err());
        // Malformed hex and wrong lengths.
        let non_hex = format!("{}g", "a".repeat(63));
        assert!(find_expected_checksum(&format!("{non_hex}  {asset}\n"), asset).is_err());
        assert!(find_expected_checksum(&format!("{}  {asset}\n", "a".repeat(63)), asset).is_err());
        assert!(find_expected_checksum(&format!("{}  {asset}\n", "a".repeat(65)), asset).is_err());
    }

    #[test]
    fn checksum_url_allowlist_and_derivation() {
        let ok = "https://github.com/roby-dev/velt/releases/download/v0.8.0/SHA256SUMS";
        assert!(is_trusted_download_url(ok, CHECKSUMS_ASSET_NAME));
        assert!(!is_trusted_download_url(
            "https://evil.example.com/roby-dev/velt/releases/download/v0.8.0/SHA256SUMS",
            CHECKSUMS_ASSET_NAME
        ));
        assert!(!is_trusted_download_url(
            "https://github.com/attacker/velt/releases/download/v0.8.0/SHA256SUMS",
            CHECKSUMS_ASSET_NAME
        ));
        assert!(!is_trusted_download_url(
            "https://github.com/roby-dev/velt/releases/download/v1/../../../../attacker/evil/releases/download/v1/SHA256SUMS",
            CHECKSUMS_ASSET_NAME
        ));
        assert!(!is_trusted_download_url(
            "https://github.com/roby-dev/velt/releases/download/v1/SHA256SUMS?x=1",
            CHECKSUMS_ASSET_NAME
        ));

        let asset = "velt-macos-arm64";
        let dl = format!("https://github.com/roby-dev/velt/releases/download/v0.8.0/{asset}");
        assert_eq!(checksums_url_for(&dl, asset).as_deref(), Some(ok));
        assert_eq!(
            checksums_url_for("https://evil.example.com/v0.8.0/velt-macos-arm64", asset),
            None
        );
    }

    fn temp_file_with(name: &str, data: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("velt_test_{}_{name}", std::process::id()));
        fs::write(&path, data).unwrap();
        path
    }

    #[test]
    fn verify_checksum_accepts_match_and_rejects_mismatch() {
        let asset = "velt-macos-arm64";
        let path = temp_file_with("verify_ok.bin", b"abc");
        let good = format!("{ABC_SHA256}  {asset}\n");
        let bad = format!("{}  {asset}\n", "0".repeat(64));
        let missing = format!("{ABC_SHA256}  something-else\n");
        let ok = verify_file_checksum(&path, &good, asset);
        let mismatch = verify_file_checksum(&path, &bad, asset);
        let no_line = verify_file_checksum(&path, &missing, asset);
        let _ = fs::remove_file(&path);
        assert!(ok.is_ok());
        assert!(mismatch.unwrap_err().contains("mismatch"));
        assert!(no_line.is_err());
    }

    #[test]
    fn checksum_parser_rejects_near_miss_names_and_takes_first_match() {
        let a = "velt-macos-arm64";
        let h = "ab".repeat(32);
        let z = "0".repeat(64);
        for n in ["velt-macos-arm64.dmg", "velt-macos-arm64x", "dist/velt-macos-arm64", "velt-macos-arm64 "] {
            assert!(find_expected_checksum(&format!("{z}  {n}\n"), a).is_err(), "{n}");
        }
        assert!(find_expected_checksum(&format!("{h}\t{a}\n"), a).is_err());
        assert!(find_expected_checksum(&format!("zz  {a}\n{h}  {a}\n"), a).is_err());
        assert_eq!(find_expected_checksum(&format!("{h}  {a}\n{z}  {a}\n"), a).unwrap(), h);
        assert_eq!(find_expected_checksum(&format!("{}  {a}\n", h.to_uppercase()), a).unwrap(), h);
    }

    #[test]
    fn checksum_url_rejects_spoofed_asset_urls() {
        let a = "velt-macos-arm64";
        for d in [
            "https://github.com/roby-dev/velt/releases/download/v1/velt-macos-arm64#f",
            "https://github.com/roby-dev/velt/releases/download/v1%2F..%2Fx/velt-macos-arm64",
            "https://github.com/roby-dev/velt/releases/download//velt-macos-arm64",
            "https://github.com/roby-dev/velt2/releases/download/v1/velt-macos-arm64",
            "https://github.com.evil.com/roby-dev/velt/releases/download/v1/velt-macos-arm64",
            "http://github.com/roby-dev/velt/releases/download/v1/velt-macos-arm64",
        ] {
            assert_eq!(checksums_url_for(d, a), None, "{d}");
        }
        assert_eq!(
            checksums_url_for(
                "https://github.com/roby-dev/velt/releases/download/velt-macos-arm64/velt-macos-arm64",
                a
            )
            .as_deref(),
            Some("https://github.com/roby-dev/velt/releases/download/velt-macos-arm64/SHA256SUMS")
        );
    }

    #[test]
    fn sha256_padding_boundaries_match_reference() {
        assert_eq!(sha256_hex_of(&[b'a'; 55]), "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318");
        assert_eq!(sha256_hex_of(&[b'a'; 56]), "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a");
        assert_eq!(sha256_hex_of(&[b'a'; 64]), "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb");
    }
}
