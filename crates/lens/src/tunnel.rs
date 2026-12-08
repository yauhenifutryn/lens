//! `lens tunnel`: a public HTTPS link in front of the daemon's local MCP server, so ChatGPT,
//! claude.ai, Codex or Viktor can reach it. Two providers:
//! - ngrok (default): the account's free static domain, so the link never changes.
//! - cloudflare: a quick tunnel with a random hostname that changes on every start.
//!
//! The public link (with the token) goes to a 0600 file and the menu bar's "Copy MCP link",
//! never to the terminal or the log.

use lens_core::config::{AppConfig, Paths};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Provider {
    Ngrok,
    Cloudflare,
}

impl Provider {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ngrok" => Some(Provider::Ngrok),
            "cloudflare" | "cloudflared" => Some(Provider::Cloudflare),
            _ => None,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Provider::Ngrok => "ngrok",
            Provider::Cloudflare => "cloudflare",
        }
    }
    /// The cloudflare files keep their original names so a tunnel started by an older build is still found.
    fn pid_file(self) -> PathBuf {
        Paths::home().join(match self { Provider::Ngrok => "ngrok.pid", Provider::Cloudflare => "tunnel.pid" })
    }
    fn url_file(self) -> PathBuf {
        Paths::home().join(match self { Provider::Ngrok => "mcp_ngrok_url.txt", Provider::Cloudflare => "mcp_public_url.txt" })
    }
    fn log_file(self) -> PathBuf {
        Paths::home().join(match self { Provider::Ngrok => "ngrok.log", Provider::Cloudflare => "tunnel.log" })
    }
    fn command(self, port: u16) -> Command {
        let mut c = match self {
            Provider::Ngrok => Command::new("ngrok"),
            Provider::Cloudflare => Command::new("cloudflared"),
        };
        match self {
            // The account's dev domain is used automatically; JSON logs make the URL easy to find.
            Provider::Ngrok => c.args(["http", &format!("127.0.0.1:{port}"), "--log", "stdout", "--log-format", "json"]),
            Provider::Cloudflare => c.args(["tunnel", "--no-autoupdate", "--url", &format!("http://127.0.0.1:{port}")]),
        };
        c
    }
    fn install_hint(self) -> &'static str {
        match self {
            Provider::Ngrok => "brew install ngrok, then ngrok config add-authtoken <token>",
            Provider::Cloudflare => "brew install cloudflared",
        }
    }
    pub fn running(self) -> Option<i32> {
        let pid: i32 = std::fs::read_to_string(self.pid_file()).ok()?.trim().parse().ok()?;
        (pid > 0 && unsafe { libc::kill(pid, 0) } == 0).then_some(pid)
    }
}

fn write_private(path: &std::path::Path, text: &str) {
    if std::fs::write(path, text).is_ok() {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn read_trimmed(p: PathBuf) -> Option<String> {
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The link to hand to an MCP client: the permanent ngrok link, else the quick tunnel, else the local one.
pub fn mcp_link() -> Option<String> {
    [Provider::Ngrok, Provider::Cloudflare]
        .into_iter()
        .find_map(|p| p.running().and_then(|_| read_trimmed(p.url_file())))
        .or_else(|| read_trimmed(Paths::home().join("mcp_connect.txt")))
}

fn host_of(url: &str) -> &str {
    url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("?")
}

/// Finds the public URL in the provider's log.
/// cloudflared prints it in a box: "|  https://<words>.trycloudflare.com  |".
/// ngrok (JSON logs) has a line with "msg":"started tunnel" and "url":"https://<name>.ngrok-free.dev".
fn find_url(p: Provider, log: &str) -> Option<String> {
    match p {
        Provider::Cloudflare => {
            log.split_whitespace().find(|w| w.starts_with("https://") && w.ends_with(".trycloudflare.com")).map(String::from)
        }
        Provider::Ngrok => log.lines().filter(|l| l.contains("\"started tunnel\"")).find_map(|l| {
            let rest = &l[l.find("\"url\":\"https://")? + 7..];
            Some(rest[..rest.find('"')?].to_string())
        }),
    }
}

/// Starts the tunnel unless it already runs; returns the public hostname. Used by the CLI and the daemon.
pub fn start(p: Provider, port: u16) -> Result<String, String> {
    if p.running().is_some() {
        return Ok(read_trimmed(p.url_file()).map(|u| host_of(&u).to_string()).unwrap_or_default());
    }
    if std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500)).is_err() {
        return Err(format!("nothing listens on 127.0.0.1:{port}; start Lens first (lens start) or run lens serve"));
    }
    let token = crate::mcp::token()?;
    let log = std::fs::File::create(p.log_file()).map_err(|e| format!("cannot write {}: {e}", p.log_file().display()))?;
    let _ = std::fs::set_permissions(p.log_file(), std::fs::Permissions::from_mode(0o600));
    let child = p
        .command(port)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0) // survives this command, the terminal and daemon restarts
        .spawn()
        .map_err(|e| format!("cannot start {} ({e}); install it with: {}", p.name(), p.install_hint()))?;
    write_private(&p.pid_file(), &format!("{}\n", child.id()));
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(300));
        if let Some(url) = find_url(p, &std::fs::read_to_string(p.log_file()).unwrap_or_default()) {
            write_private(&p.url_file(), &format!("{url}/mcp/{token}\n"));
            return Ok(host_of(&url).to_string());
        }
        if p.running().is_none() {
            break; // exited early: bad authtoken, another agent session, no network
        }
    }
    Err(format!("{} gave no URL; see {}", p.name(), p.log_file().display()))
}

fn status_line(p: Provider) -> String {
    match p.running() {
        Some(pid) => format!("{}: running (pid {pid}) at https://{}", p.name(),
                             host_of(&read_trimmed(p.url_file()).unwrap_or_default())),
        None => format!("{}: not running", p.name()),
    }
}

pub fn run(action: &str, provider: Option<String>) -> ExitCode {
    let config = AppConfig::load_or_create(&Paths::config()).unwrap_or_default();
    let port = config.mcp.port;
    let chosen = provider.or(config.mcp.tunnel.clone()).unwrap_or_else(|| "ngrok".into());
    let Some(p) = Provider::parse(&chosen) else {
        eprintln!("unknown provider '{chosen}': use ngrok or cloudflare");
        return ExitCode::FAILURE;
    };
    match action {
        "status" => {
            println!("{}", status_line(Provider::Ngrok));
            println!("{}", status_line(Provider::Cloudflare));
            if let Some(link) = mcp_link() {
                println!("menu bar > Copy MCP link gives: https://{}/mcp/<token>", host_of(&link));
            }
            ExitCode::SUCCESS
        }
        "stop" => {
            if let Some(pid) = p.running() {
                unsafe { libc::kill(pid, libc::SIGTERM) };
            }
            let _ = std::fs::remove_file(p.pid_file());
            let _ = std::fs::remove_file(p.url_file());
            println!("{} tunnel stopped", p.name());
            ExitCode::SUCCESS
        }
        "start" => match start(p, port) {
            Ok(host) => {
                println!("{} tunnel up at https://{host}", p.name());
                println!("MCP link (contains the token): {} or menu bar > Copy MCP link", p.url_file().display());
                if p == Provider::Cloudflare {
                    println!("the hostname is random and changes on every start");
                }
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
        other => {
            eprintln!("unknown action '{other}': use start, stop or status");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_ngrok_url_in_json_logs() {
        let log = concat!(
            r#"{"lvl":"info","msg":"starting web service","addr":"127.0.0.1:4040"}"#, "\n",
            r#"{"addr":"http://127.0.0.1:47470","lvl":"info","msg":"started tunnel","name":"command_line","url":"https://a-b-c.ngrok-free.dev"}"#, "\n",
        );
        assert_eq!(find_url(Provider::Ngrok, log).as_deref(), Some("https://a-b-c.ngrok-free.dev"));
        assert_eq!(find_url(Provider::Ngrok, r#"{"msg":"starting web service"}"#), None);
    }

    #[test]
    fn finds_the_cloudflare_url_in_its_box() {
        let log = "INF |  https://four-random-words-here.trycloudflare.com  |\n";
        assert_eq!(find_url(Provider::Cloudflare, log).as_deref(), Some("https://four-random-words-here.trycloudflare.com"));
    }
}
