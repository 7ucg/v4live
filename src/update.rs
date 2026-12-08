//! Build version + a lightweight update check.
//!
//! The check shells out to `git ls-remote` (no HTTP/TLS dependency) to read the
//! latest commit on the repo's `main`, and compares it to the commit stamped in
//! at build time. User-initiated only — nothing phones home on its own.

const REPO: &str = "https://github.com/7ucg/v4live.git";

/// The commit this binary was built from, if `build.rs` could stamp one.
pub fn local_sha() -> Option<&'static str> {
    match option_env!("V4LIVE_GIT_SHA") {
        Some(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// Short form of the local commit for display ("dev" if unstamped).
pub fn short_local() -> String {
    local_sha()
        .map(|s| s[..7.min(s.len())].to_string())
        .unwrap_or_else(|| "dev".into())
}

fn short(sha: &str) -> &str {
    &sha[..7.min(sha.len())]
}

/// Query the remote `main` head and compare. Blocking — run off the UI thread.
pub fn check() -> String {
    let out = std::process::Command::new("git")
        .args(["ls-remote", REPO, "refs/heads/main"])
        .output();
    let o = match out {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            return format!(
                "check failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            )
        }
        Err(e) => return format!("check failed ({e}); git is required"),
    };
    let text = String::from_utf8_lossy(&o.stdout);
    let remote = match text.split_whitespace().next() {
        Some(s) if !s.is_empty() => s,
        _ => return "no remote revision found".into(),
    };
    match local_sha() {
        None => format!(
            "latest is {}; this build carries no version stamp",
            short(remote)
        ),
        Some(local) if local == remote => format!("up to date ({})", short(local)),
        Some(local) => format!(
            "update available: {} → {}  (git pull && ./install.sh)",
            short(local),
            short(remote)
        ),
    }
}
