use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

pub const GITHUB_REPO: &str = "zxch3n/offcut";
const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct UpdateOptions {
    pub check_only: bool,
    pub target_version: Option<String>,
    pub force: bool,
    pub json: bool,
    pub use_color: bool,
}

#[derive(Debug, Serialize)]
pub struct JsonUpdateResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub updated: bool,
    pub binary_path: String,
    pub download_url: Option<String>,
    pub npx_cache_detected: bool,
}

#[derive(Debug, Deserialize)]
struct GithubRelease {
    tag_name: String,
}

pub fn run_update(opts: &UpdateOptions) -> Result<()> {
    let current_exe =
        env::current_exe().context("failed to locate current offcut executable path")?;
    let current_exe = fs::canonicalize(&current_exe).unwrap_or(current_exe);
    let in_npx_cache = is_in_npx_cache(&current_exe);

    let agent = build_http_agent();
    let target_tag = match &opts.target_version {
        Some(raw) => normalize_tag(raw)?,
        None => fetch_latest_tag(&agent)?,
    };
    let latest_version = target_tag.trim_start_matches('v').to_string();
    let update_available = compare_semver(&latest_version, CURRENT_VERSION)
        .map(|ord| ord.is_gt())
        .unwrap_or(latest_version != CURRENT_VERSION);

    let target_triple = compile_target_triple()?;
    let download_url = build_download_url(&latest_version, target_triple);

    if opts.check_only || (!update_available && !opts.force) {
        if opts.json {
            let payload = JsonUpdateResult {
                current_version: CURRENT_VERSION.to_string(),
                latest_version,
                update_available,
                updated: false,
                binary_path: current_exe.display().to_string(),
                download_url: update_available.then_some(download_url),
                npx_cache_detected: in_npx_cache,
            };
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            let reset = if opts.use_color { "\x1b[0m" } else { "" };
            let green = if opts.use_color { "\x1b[1;92m" } else { "" };
            let yellow = if opts.use_color { "\x1b[1;93m" } else { "" };
            let dim = if opts.use_color { "\x1b[2m" } else { "" };
            if update_available {
                println!(
                    "{yellow}Update available:{reset} v{CURRENT_VERSION} -> v{latest_version}"
                );
                if in_npx_cache {
                    println!(
                        "{dim}Running from an npx cache; run `npx offcut@latest` or `npm i -g offcut@latest` to update.{reset}"
                    );
                } else {
                    println!("Run `offcut update` to install v{latest_version}.");
                }
            } else {
                println!("{green}offcut v{CURRENT_VERSION} is already up to date.{reset}");
            }
        }
        return Ok(());
    }

    if !opts.json {
        println!("Updating offcut v{CURRENT_VERSION} -> v{latest_version} ({target_triple})...");
        println!("Downloading {download_url}");
    }

    let parent_dir = current_exe
        .parent()
        .ok_or_else(|| anyhow!("cannot determine parent directory of {:?}", current_exe))?;

    let tmp_path = unique_temp_path(parent_dir);
    let download_res = download_binary(&agent, &download_url, &tmp_path);
    if let Err(err) = download_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o755)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).context("failed to mark downloaded binary executable");
        }
    }

    // Sanity-check that the downloaded binary actually executes before swapping it in.
    if let Err(err) = verify_downloaded_binary(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = replace_executable(&tmp_path, &current_exe) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed to replace {:?}; if installed via npm globally, try `npm i -g offcut@latest`",
                current_exe
            )
        });
    }

    if opts.json {
        let payload = JsonUpdateResult {
            current_version: CURRENT_VERSION.to_string(),
            latest_version,
            update_available,
            updated: true,
            binary_path: current_exe.display().to_string(),
            download_url: Some(download_url),
            npx_cache_detected: in_npx_cache,
        };
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        let reset = if opts.use_color { "\x1b[0m" } else { "" };
        let green = if opts.use_color { "\x1b[1;92m" } else { "" };
        let dim = if opts.use_color { "\x1b[2m" } else { "" };
        println!(
            "{green}Updated offcut to v{latest_version}{reset} ({})",
            current_exe.display()
        );
        if in_npx_cache {
            println!(
                "{dim}Note: this binary is inside an npx cache; next time you can also run `npx offcut@latest`.{reset}"
            );
        }
    }

    Ok(())
}

fn build_http_agent() -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .user_agent(&format!("offcut/{CURRENT_VERSION}"));

    if let Some(proxy_url) = env_proxy_url()
        && let Ok(proxy) = ureq::Proxy::new(&proxy_url)
    {
        builder = builder.proxy(proxy);
    }

    builder.build()
}

fn fetch_latest_tag(agent: &ureq::Agent) -> Result<String> {
    if let Ok(api_base) = env::var("OFFCUT_API_BASE")
        && !api_base.trim().is_empty()
    {
        return fetch_latest_tag_from_api(agent, api_base.trim());
    }

    // Primary path: GitHub web redirect (`302 -> .../releases/tag/vX.Y.Z`).
    // Unlike `api.github.com`, this avoids the 60 req/hr unauthenticated IP rate limit.
    if let Ok(tag) = fetch_latest_tag_from_redirect() {
        return Ok(tag);
    }

    // Fallback: GitHub REST API (honors GITHUB_TOKEN / GH_TOKEN if set).
    fetch_latest_tag_from_api(agent, "https://api.github.com")
}

fn fetch_latest_tag_from_redirect() -> Result<String> {
    let mut builder = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(30))
        .user_agent(&format!("offcut/{CURRENT_VERSION}"));

    if let Some(proxy_url) = env_proxy_url()
        && let Ok(proxy) = ureq::Proxy::new(&proxy_url)
    {
        builder = builder.proxy(proxy);
    }

    let url = format!("https://github.com/{GITHUB_REPO}/releases/latest");
    let response = builder
        .build()
        .head(&url)
        .call()
        .with_context(|| format!("failed to query latest release redirect at {url}"))?;

    let location = response
        .header("location")
        .ok_or_else(|| anyhow!("missing Location header from {url}"))?;
    let raw_tag = location
        .rsplit('/')
        .next()
        .ok_or_else(|| anyhow!("unexpected redirect Location {location:?}"))?;
    normalize_tag(raw_tag)
}

fn fetch_latest_tag_from_api(agent: &ureq::Agent, api_base: &str) -> Result<String> {
    let url = format!(
        "{}/repos/{GITHUB_REPO}/releases/latest",
        api_base.trim_end_matches('/')
    );

    let mut req = agent.get(&url).set("Accept", "application/vnd.github+json");
    if let Some(token) = env::var("GITHUB_TOKEN")
        .ok()
        .or_else(|| env::var("GH_TOKEN").ok())
        .filter(|s| !s.trim().is_empty())
    {
        req = req.set("Authorization", &format!("Bearer {}", token.trim()));
    }

    let response = req
        .call()
        .with_context(|| format!("failed to check latest release from {url}"))?;

    let release: GithubRelease = response
        .into_json()
        .context("failed to parse GitHub release metadata")?;
    normalize_tag(&release.tag_name)
}

fn env_proxy_url() -> Option<String> {
    env::var("HTTPS_PROXY")
        .ok()
        .or_else(|| env::var("https_proxy").ok())
        .or_else(|| env::var("HTTP_PROXY").ok())
        .or_else(|| env::var("http_proxy").ok())
        .filter(|s| !s.trim().is_empty())
}

fn normalize_tag(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("version tag cannot be empty");
    }
    let version_part = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if parse_semver(version_part).is_none() {
        bail!("invalid version {raw:?}; expected semver like 0.4.0 or v0.4.0");
    }
    Ok(format!("v{version_part}"))
}

fn build_download_url(version: &str, target: &str) -> String {
    let base = env::var("OFFCUT_DOWNLOAD_BASE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("https://github.com/{GITHUB_REPO}/releases/download"));
    let ext = if cfg!(windows) { ".exe" } else { "" };
    format!(
        "{}/v{version}/offcut-v{version}-{target}{ext}",
        base.trim_end_matches('/')
    )
}

fn compile_target_triple() -> Result<&'static str> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Ok("aarch64-apple-darwin")
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        Ok("x86_64-apple-darwin")
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Ok("x86_64-unknown-linux-gnu")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Ok("aarch64-unknown-linux-gnu")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Ok("x86_64-pc-windows-msvc")
    }
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64"),
    )))]
    {
        bail!(
            "prebuilt updates are not available for {}/{}",
            env::consts::OS,
            env::consts::ARCH
        )
    }
}

fn unique_temp_path(parent: &Path) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let ext = if cfg!(windows) { ".exe" } else { "" };
    parent.join(format!(
        ".offcut-update-{}-{stamp}{ext}",
        std::process::id()
    ))
}

fn download_binary(agent: &ureq::Agent, url: &str, dest: &Path) -> Result<()> {
    let response = agent
        .get(url)
        .call()
        .with_context(|| format!("failed to download binary from {url}"))?;
    let mut reader = response.into_reader();
    let mut file = fs::File::create(dest)
        .with_context(|| format!("failed to create temporary update file {:?}", dest))?;
    let written = io::copy(&mut reader, &mut file)
        .with_context(|| format!("failed to write downloaded binary to {:?}", dest))?;
    file.flush()?;
    if written < 1024 {
        bail!("downloaded file is unexpectedly small ({written} bytes)");
    }
    Ok(())
}

fn verify_downloaded_binary(path: &Path) -> Result<()> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .with_context(|| format!("downloaded binary failed to execute ({:?})", path))?;
    if !output.status.success() {
        bail!(
            "downloaded binary exited with status {} during verification",
            output.status
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.trim().starts_with("offcut ") {
        bail!("downloaded binary produced unexpected version output: {stdout:?}");
    }
    Ok(())
}

#[cfg(unix)]
fn replace_executable(new_bin: &Path, current_exe: &Path) -> Result<()> {
    fs::rename(new_bin, current_exe)?;
    Ok(())
}

#[cfg(windows)]
fn replace_executable(new_bin: &Path, current_exe: &Path) -> Result<()> {
    let backup = current_exe.with_extension("exe.old");
    let _ = fs::remove_file(&backup);
    fs::rename(current_exe, &backup)?;
    if let Err(err) = fs::rename(new_bin, current_exe) {
        let _ = fs::rename(&backup, current_exe);
        return Err(err.into());
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}

fn is_in_npx_cache(exe: &Path) -> bool {
    exe.components()
        .any(|c| c.as_os_str() == "_npx" || c.as_os_str() == ".pnpm-store")
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let core = raw.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn compare_semver(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    Some(parse_semver(a)?.cmp(&parse_semver(b)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_multi_digit_versions() {
        assert_eq!(
            compare_semver("0.10.0", "0.4.0"),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(
            compare_semver("0.4.0", "0.4.0"),
            Some(std::cmp::Ordering::Equal)
        );
        assert_eq!(
            compare_semver("0.3.9", "0.4.0"),
            Some(std::cmp::Ordering::Less)
        );
        assert_eq!(
            compare_semver("1.0.0", "0.99.99"),
            Some(std::cmp::Ordering::Greater)
        );
    }

    #[test]
    fn normalize_tag_accepts_v_prefix_and_rejects_garbage() {
        assert_eq!(normalize_tag("0.4.0").unwrap(), "v0.4.0");
        assert_eq!(normalize_tag("v1.2.3").unwrap(), "v1.2.3");
        assert!(normalize_tag("not-a-version").is_err());
        assert!(normalize_tag("").is_err());
    }

    #[test]
    fn download_url_points_to_offcut_repo() {
        let url = build_download_url("0.4.0", "aarch64-apple-darwin");
        assert!(
            url.contains(
                "zxch3n/offcut/releases/download/v0.4.0/offcut-v0.4.0-aarch64-apple-darwin"
            )
        );
    }
}
