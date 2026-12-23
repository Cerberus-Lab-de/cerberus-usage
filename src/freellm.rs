//! FreeLLM address parsing, validation and TCP preflight.
//!
//! Only `127.0.0.1`, `localhost`, `[::1]` over http/https are accepted.
//! The preflight is a plain TCP connect with a 1 s budget, writing nothing.

use std::ffi::OsString;
use std::net::{SocketAddr, ToSocketAddrs, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default FreeLLMAPI URL.
pub const DEFAULT_URL: &str = "http://127.0.0.1:31415";

/// Where to get FreeLLMAPI. Fixed on purpose: nothing from the settings decides what the browser opens.
pub const WEBSITE: &str = "https://freellmapi.co";

/// Whether the FreeLLMAPI desktop app is on this PC: its program in one of the usual folders, or
/// the Microsoft Store package. The data folder does not count, it survives an uninstall. Only
/// asked after the preflight failed, so a server running elsewhere never depends on this answer.
pub fn installed(
    env: &dyn Fn(&str) -> Option<OsString>,
    is_file: &dyn Fn(&Path) -> bool,
    entries: &dyn Fn(&Path) -> Vec<String>,
) -> bool {
    let base = |var: &str| env(var).filter(|v| !v.is_empty()).map(PathBuf::from);
    let program = |root: PathBuf| is_file(&root.join("freellmapi-desktop").join("FreeLLMAPI.exe"));
    let local = base("LOCALAPPDATA");
    local.clone().is_some_and(|l| program(l.join("Programs")))
        || base("ProgramFiles").is_some_and(program)
        || local.is_some_and(|l| {
            entries(&l.join("Packages")).iter().any(|name| name.starts_with("TashAhmed.FreeLLMAPI_"))
        })
}

/// [`installed`] against this PC.
pub fn installed_here() -> bool {
    installed(&crate::paths::real_env, &|p| p.is_file(), &|dir| {
        std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default()
    })
}

/// URL scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Http,
    Https,
}

impl Scheme {
    fn default_port(self) -> u16 {
        match self {
            Scheme::Http => 80,
            Scheme::Https => 443,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Scheme::Http => "http",
            Scheme::Https => "https",
        }
    }
}

/// Parsed and validated FreeLLM URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalUrl {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
}

impl LocalUrl {
    /// Canonical `scheme://host:port` without trailing slash. An IPv6 literal host (`::1`) is
    /// bracketed (`http://[::1]:31415`), so the result parses back through `parse_local_url`.
    pub fn to_base_url(&self) -> String {
        if self.host.contains(':') {
            format!("{}://[{}]:{}", self.scheme.as_str(), self.host, self.port)
        } else {
            format!("{}://{}:{}", self.scheme.as_str(), self.host, self.port)
        }
    }
}

/// Errors from `parse_local_url`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    Empty,
    Scheme,
    Host,
    Port,
    Userinfo,
    Path,
}

/// Parses and validates a FreeLLM address.
///
/// Rules:
/// - Leading/trailing whitespace is trimmed.
/// - Scheme case-insensitive: `http` or `https`.
/// - Host equals `127.0.0.1`, `localhost`, or `[::1]` (case-insensitive, no trailing dot).
/// - Port optional; defaults to 80/443 by scheme. Must be 1..=65535.
/// - No `@` (userinfo), no path beyond `/`, no query, no fragment.
/// - Hand-written parser, no URL crate.
pub fn parse_local_url(s: &str) -> Result<LocalUrl, UrlError> {
    let s = s.trim();
    if s.is_empty() {
        return Err(UrlError::Empty);
    }

    // scheme
    let (scheme, rest) = if let Some(r) = s.strip_prefix("http://") {
        (Scheme::Http, r)
    } else if let Some(r) = s.strip_prefix("https://") {
        (Scheme::Https, r)
    } else if let Some(r) = s.strip_prefix("HTTP://") {
        (Scheme::Http, r)
    } else if let Some(r) = s.strip_prefix("HTTPS://") {
        (Scheme::Https, r)
    } else {
        return Err(UrlError::Scheme);
    };

    // userinfo check: must not contain '@'
    if rest.contains('@') {
        return Err(UrlError::Userinfo);
    }

    // host:port split (IPv6 in brackets handled)
    let (host_port, rest_after_host) = if rest.starts_with('[') {
        // IPv6: [::1]:port
        if let Some(idx) = rest.find(']') {
            (&rest[..=idx], &rest[idx + 1..])
        } else {
            return Err(UrlError::Host);
        }
    } else {
        // find ':' for port or '/' for path
        if let Some(idx) = rest.find(':') {
            (&rest[..idx], &rest[idx..])
        } else if let Some(idx) = rest.find('/') {
            (&rest[..idx], &rest[idx..])
        } else {
            (rest, "")
        }
    };

    // host validation
    let host = if host_port.starts_with('[') && host_port.ends_with(']') {
        &host_port[1..host_port.len() - 1]
    } else {
        host_port
    };
    let host_lc = host.to_ascii_lowercase();
    let is_valid_host = matches!(host_lc.as_str(), "127.0.0.1" | "localhost" | "::1");
    if !is_valid_host || host.ends_with('.') {
        return Err(UrlError::Host);
    }

    // port
    let port = if rest_after_host.starts_with(':') {
        let port_str = &rest_after_host[1..];
        // port ends at '/' or end
        let port_str = port_str.split('/').next().unwrap_or(port_str);
        let p: u16 = port_str.parse().map_err(|_| UrlError::Port)?;
        if p == 0 {
            return Err(UrlError::Port);
        }
        p
    } else {
        scheme.default_port()
    };

    // path must be empty or "/"
    let path = if let Some(port_tail) = rest_after_host.strip_prefix(':') {
        // port ends at '/' or end
        port_tail.strip_prefix('/').unwrap_or("")
    } else {
        rest_after_host
    };
    if !path.is_empty() {
        return Err(UrlError::Path);
    }

    // reject query/fragment
    if s.contains('?') || s.contains('#') {
        return Err(UrlError::Path);
    }

    Ok(LocalUrl {
        scheme,
        host: host.to_string(),
        port,
    })
}

/// TCP preflight: resolve `host:port` and try every address with a connect timeout.
/// Returns `true` if at least one connect succeeds within `budget`.
pub fn preflight(url: &LocalUrl, budget: Duration) -> bool {
    let target = format!("{}:{}", url.host, url.port);
    let addrs: Vec<SocketAddr> = match target.to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(_) => return false,
    };

    let start = std::time::Instant::now();
    for addr in addrs {
        let remaining = budget.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            break;
        }
        if TcpStream::connect_timeout(&addr, remaining).is_ok() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_default() {
        let u = parse_local_url(DEFAULT_URL).expect("default url");
        assert_eq!(u.scheme, Scheme::Http);
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, 31415);
        assert_eq!(u.to_base_url(), DEFAULT_URL);
    }

    #[test]
    fn accepts_localhost_and_ipv6_and_trims() {
        let u = parse_local_url(" http://LOCALHOST:8080/ ").expect("localhost trimmed");
        assert_eq!(u.scheme, Scheme::Http);
        assert_eq!(u.host, "LOCALHOST");
        assert_eq!(u.port, 8080);

        let u = parse_local_url("https://[::1]:9").expect("ipv6");
        assert_eq!(u.scheme, Scheme::Https);
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 9);

        let u = parse_local_url("http://localhost").expect("localhost default port");
        assert_eq!(u.port, 80);
    }

    #[test]
    fn rejects_foreign_hosts() {
        assert_eq!(parse_local_url("http://evil.test"), Err(UrlError::Host));
        assert_eq!(parse_local_url("http://127.0.0.1.evil.test"), Err(UrlError::Host));
        assert_eq!(parse_local_url("http://localhost."), Err(UrlError::Host));
        assert_eq!(parse_local_url("http://10.0.0.5:1"), Err(UrlError::Host));
        assert_eq!(parse_local_url("http://0.0.0.0:1"), Err(UrlError::Host));
    }

    #[test]
    fn rejects_userinfo() {
        assert_eq!(parse_local_url("http://localhost@evil.test"), Err(UrlError::Userinfo));
        assert_eq!(parse_local_url("http://127.0.0.1:31415@evil.test"), Err(UrlError::Userinfo));
    }

    #[test]
    fn rejects_scheme_port_path_and_empty() {
        assert_eq!(parse_local_url("ftp://localhost"), Err(UrlError::Scheme));
        assert_eq!(parse_local_url("http://localhost:99999"), Err(UrlError::Port));
        assert_eq!(parse_local_url("http://localhost:0"), Err(UrlError::Port));
        assert_eq!(parse_local_url("http://localhost/v1?x=1"), Err(UrlError::Path));
        assert_eq!(parse_local_url(""), Err(UrlError::Empty));
        assert_eq!(parse_local_url("   "), Err(UrlError::Empty));
    }

    #[test]
    fn base_url_round_trips_for_every_accepted_host() {
        for host in ["127.0.0.1", "localhost", "::1"] {
            for scheme in [Scheme::Http, Scheme::Https] {
                let u = LocalUrl { scheme, host: host.to_string(), port: 31413 };
                let base = u.to_base_url();
                assert_eq!(parse_local_url(&base), Ok(u.clone()), "{base}");
            }
        }
        let v6 = LocalUrl { scheme: Scheme::Http, host: "::1".into(), port: 31413 };
        assert_eq!(v6.to_base_url(), "http://[::1]:31413", "IPv6 literals are bracketed");
    }

    #[test]
    fn installed_is_found_by_the_program_or_the_store_package() {
        use std::ffi::OsString;
        use std::path::Path;
        let env = |name: &str| match name {
            "LOCALAPPDATA" => Some(OsString::from("L")),
            "APPDATA" => Some(OsString::from("R")),
            "ProgramFiles" => Some(OsString::from("P")),
            _ => None,
        };
        let no_packages = |_: &Path| Vec::new();
        for present in [
            Path::new("L").join("Programs").join("freellmapi-desktop").join("FreeLLMAPI.exe"),
            Path::new("P").join("freellmapi-desktop").join("FreeLLMAPI.exe"),
        ] {
            assert!(installed(&env, &|p| p == present, &no_packages), "{}", present.display());
        }
        let store = |p: &Path| {
            assert_eq!(p, Path::new("L").join("Packages"));
            vec!["Other_1".to_string(), "TashAhmed.FreeLLMAPI_abc123".to_string()]
        };
        assert!(installed(&env, &|_| false, &store), "the Microsoft Store build");
        // The data folder survives an uninstall, so it proves nothing.
        assert!(!installed(&env, &|p| p == Path::new("R").join("FreeLLMAPI"), &no_packages));
        assert!(!installed(&env, &|_| false, &no_packages));
        assert!(!installed(&|_| None, &|_| true, &store), "no environment, nothing to look at");
    }

    #[test]
    fn preflight_reaches_a_listening_local_port() {
        // Never the real FreeLLMAPI port: an ephemeral port picked by the OS.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = LocalUrl { scheme: Scheme::Http, host: "127.0.0.1".into(), port };
        assert!(preflight(&url, Duration::from_secs(1)));
        drop(listener); // kept alive across the preflight on purpose
    }

    #[test]
    fn preflight_reaches_a_listening_ipv6_loopback_port() {
        // Skipped (not failed) on a machine without IPv6 loopback.
        let Ok(listener) = std::net::TcpListener::bind("[::1]:0") else { return };
        let port = listener.local_addr().unwrap().port();
        let url = LocalUrl { scheme: Scheme::Http, host: "::1".into(), port };
        assert!(preflight(&url, Duration::from_secs(1)));
        drop(listener);
    }

    #[test]
    fn preflight_fails_against_a_closed_local_port() {
        // Bind, read the port, close it again, then connect: nothing listens there any more. Up to
        // three fresh ports in case another process grabbed the freed one in between.
        let mut reached = true;
        for _ in 0..3 {
            let port = {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                listener.local_addr().unwrap().port()
            };
            let url = LocalUrl { scheme: Scheme::Http, host: "127.0.0.1".into(), port };
            reached = preflight(&url, Duration::from_secs(1));
            if !reached {
                break;
            }
        }
        assert!(!reached, "a closed port must not count as reachable");
    }

    #[test]
    fn preflight_localhost_port_zero_is_false() {
        // port 0 never succeeds
        assert!(!preflight(&LocalUrl { scheme: Scheme::Http, host: "127.0.0.1".into(), port: 0 }, Duration::from_millis(100)));
    }
}