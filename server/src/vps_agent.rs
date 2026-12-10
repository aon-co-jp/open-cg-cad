//! VPS(レンタルサーバー)への自動読み書き(SSH鍵経由、2026-08-27新設)。
//!
//! ユーザー指示「半導体/CPU/NPU/GPU・自動車/バイク/新幹線/リニア
//! モーターカー/航空機の古い図面に対し、指示書や再設計図とVPS/
//! レンタルサーバー読み書きで照らし合わせて再設計する」への対応の
//! 一部。VPSへの安全な読み書きの実装は、`open-english/server/src/
//! vps_agent.rs`(2026-08-20新設、実機検証済み)のセキュリティ設計を
//! そのまま移植したもの——車輪の再発明を避け、同じ設計判断を踏襲する。
//!
//! ## セキュリティ設計(open-english側と同一方針、詳細略さず記載)
//!
//! - 秘密鍵のパスは`OPEN_CG_CAD_VPS_SSH_KEY_PATH`環境変数で指定し、
//!   サーバープロセス側でのみ読み込む。ブラウザへは一切送信しない。
//! - 接続先ホスト・ユーザー名も`OPEN_CG_CAD_VPS_HOST`
//!   (`host:port`または`host`、既定ポート22)・`OPEN_CG_CAD_VPS_USER`
//!   環境変数で固定する(リクエストからは受け取らない)。
//! - **任意のシェルコマンド実行は一切許可しない**。実行するのは
//!   「読み込み対象パスの`cat`」「書き込み対象パスへの`cat >`」の
//!   2種類のみ。
//! - 読み書き対象パスは`OPEN_CG_CAD_VPS_ALLOWED_PATHS`環境変数
//!   (セミコロン区切りの絶対パス一覧)で許可されたディレクトリ配下に
//!   限定する。未設定・空なら常に拒否(オプトイン方式)。
//! - シェルインジェクション対策として単一引用符クォート+`..`拒否。
//! - ホスト鍵は known_hosts(`OPEN_CG_CAD_VPS_KNOWN_HOSTS`、既定
//!   `~/.ssh/known_hosts`)と必ず照合し、未知・不一致の鍵は接続を拒否する
//!   (2026-12-10、russh から依存ゼロの rstd-ssh へ置き換え)。
//! - 対応する鍵は ssh-ed25519(暗号化なしの OpenSSH 形式)のみ。

use anyhow::{bail, Context, Result};
use rstd_ssh::client::{self, Config, Handle, KnownHostsHandler};
use rstd_ssh::{ChannelMsg, KnownHosts, PrivateKey};
use std::sync::Arc;

fn allowed_remote_dirs() -> Vec<String> {
    std::env::var("OPEN_CG_CAD_VPS_ALLOWED_PATHS")
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn validate_remote_path(requested: &str) -> Result<()> {
    if requested.contains("..") {
        bail!("path must not contain '..' / パスに'..'を含めることはできません");
    }
    if !requested.starts_with('/') {
        bail!("path must be an absolute remote path starting with '/' / リモート側の絶対パス('/'始まり)を指定してください");
    }
    let allowed = allowed_remote_dirs();
    if allowed.is_empty() {
        bail!("VPS agent is disabled: set OPEN_CG_CAD_VPS_ALLOWED_PATHS to opt in / VPSエージェントは無効です(OPEN_CG_CAD_VPS_ALLOWED_PATHSで許可パスを設定してください)");
    }
    if !allowed.iter().any(|dir| requested.starts_with(dir.as_str())) {
        bail!("path {requested:?} is outside the allowed remote directories / 許可されたリモートディレクトリの範囲外です");
    }
    Ok(())
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r#"'"'"'"#))
}

struct VpsConfig {
    host: String,
    port: u16,
    user: String,
    key_path: String,
    known_hosts_path: String,
}

fn config_from_env() -> Result<VpsConfig> {
    let host_raw = std::env::var("OPEN_CG_CAD_VPS_HOST").context("OPEN_CG_CAD_VPS_HOST is not set")?;
    let (host, port) = match host_raw.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().context("invalid port in OPEN_CG_CAD_VPS_HOST")?),
        None => (host_raw, 22u16),
    };
    let user = std::env::var("OPEN_CG_CAD_VPS_USER").context("OPEN_CG_CAD_VPS_USER is not set")?;
    let key_path = std::env::var("OPEN_CG_CAD_VPS_SSH_KEY_PATH").context("OPEN_CG_CAD_VPS_SSH_KEY_PATH is not set")?;
    let known_hosts_path = match std::env::var("OPEN_CG_CAD_VPS_KNOWN_HOSTS") {
        Ok(p) if !p.trim().is_empty() => p,
        _ => {
            let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).context("set OPEN_CG_CAD_VPS_KNOWN_HOSTS (no HOME/USERPROFILE to find ~/.ssh/known_hosts)")?;
            format!("{home}/.ssh/known_hosts")
        }
    };
    Ok(VpsConfig { host, port, user, key_path, known_hosts_path })
}

/// Connect, verify the host key against known_hosts (unknown or changed keys
/// are refused) and authenticate with the ssh-ed25519 key.
fn connect(cfg: &VpsConfig) -> Result<Handle> {
    let known = KnownHosts::load(&cfg.known_hosts_path).with_context(|| format!("failed to read known_hosts {}", cfg.known_hosts_path))?;
    let handler = KnownHostsHandler::new(cfg.host.clone(), cfg.port, known);
    let mut session = client::connect(Arc::new(Config::default()), (cfg.host.as_str(), cfg.port), handler).context("failed to connect to VPS over SSH (host key must be in known_hosts)")?;
    let text = std::fs::read_to_string(&cfg.key_path).with_context(|| format!("failed to read SSH private key from {}", cfg.key_path))?;
    let key = PrivateKey::from_openssh(&text).with_context(|| format!("failed to load SSH private key from {} (ssh-ed25519, unencrypted)", cfg.key_path))?;
    if !session.authenticate_publickey(&cfg.user, &key).context("SSH publickey authentication failed")? {
        bail!("SSH authentication was rejected by the VPS / VPS側でSSH認証が拒否されました");
    }
    Ok(session)
}

/// Run one fixed command, optionally feeding stdin; returns (stdout, stderr, exit status).
fn run(command: String, stdin: Option<Vec<u8>>) -> Result<(Vec<u8>, Vec<u8>, Option<u32>)> {
    let cfg = config_from_env()?;
    let mut session = connect(&cfg)?;
    let mut channel = session.channel_open_session().context("failed to open SSH channel")?;
    channel.exec(true, command.as_bytes()).context("failed to exec remote command")?;
    if let Some(input) = stdin {
        channel.data(&input).context("failed to write to remote stdin")?;
        channel.eof().context("failed to send EOF to remote command")?;
    }
    let (mut stdout, mut stderr, mut exit_status) = (Vec::new(), Vec::new(), None);
    while let Some(msg) = channel.wait().context("SSH channel error")? {
        match msg {
            ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, .. } => stderr.extend_from_slice(&data),
            ChannelMsg::ExitStatus { exit_status: code } => exit_status = Some(code),
            _ => {}
        }
    }
    drop(channel);
    let _ = session.disconnect(11, "done", "");
    Ok((stdout, stderr, exit_status))
}

async fn run_blocking(command: String, stdin: Option<Vec<u8>>) -> Result<(Vec<u8>, Vec<u8>, Option<u32>)> {
    tokio::task::spawn_blocking(move || run(command, stdin)).await.context("SSH worker task failed")?
}

/// 固定コマンド(`cat <path>`)のみを実行し、標準出力全体を返す。
pub async fn read_file(requested_path: &str) -> Result<String> {
    validate_remote_path(requested_path)?;
    let (stdout, stderr, exit_status) = run_blocking(format!("cat {}", shell_quote(requested_path)), None).await?;
    match exit_status {
        Some(0) => Ok(String::from_utf8(stdout).context("remote file content is not valid UTF-8 (binary files are not supported by this endpoint)")?),
        Some(code) => bail!("remote `cat` exited with status {code}: {}", String::from_utf8_lossy(&stderr)),
        None => bail!("remote command did not report an exit status"),
    }
}

/// 固定コマンド(`cat > <path>`)のみを実行し、内容を書き込む。
pub async fn write_file(requested_path: &str, content: &str) -> Result<()> {
    validate_remote_path(requested_path)?;
    let (_, stderr, exit_status) = run_blocking(format!("cat > {}", shell_quote(requested_path)), Some(content.as_bytes().to_vec())).await?;
    match exit_status {
        Some(0) => Ok(()),
        Some(code) => bail!("remote write exited with status {code}: {}", String::from_utf8_lossy(&stderr)),
        None => bail!("remote command did not report an exit status"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static ENV_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn rejects_paths_outside_allowed_dirs_without_env() {
        let _guard = ENV_TEST_LOCK.lock().unwrap();
        std::env::remove_var("OPEN_CG_CAD_VPS_ALLOWED_PATHS");
        assert!(validate_remote_path("/etc/passwd").is_err());
    }

    #[test]
    fn rejects_dotdot_traversal() {
        let _guard = ENV_TEST_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("OPEN_CG_CAD_VPS_ALLOWED_PATHS", "/home/deploy/designs");
        }
        assert!(validate_remote_path("/home/deploy/designs/../../etc/passwd").is_err());
        unsafe {
            std::env::remove_var("OPEN_CG_CAD_VPS_ALLOWED_PATHS");
        }
    }

    #[test]
    fn accepts_paths_within_allowed_dir() {
        let _guard = ENV_TEST_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("OPEN_CG_CAD_VPS_ALLOWED_PATHS", "/home/deploy/designs");
        }
        assert!(validate_remote_path("/home/deploy/designs/engine.json").is_ok());
        unsafe {
            std::env::remove_var("OPEN_CG_CAD_VPS_ALLOWED_PATHS");
        }
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("it's a path"), r#"'it'"'"'s a path'"#);
    }

    /// Live round trip; runs only when OPEN_CG_CAD_VPS_LIVE_TEST=1 and the
    /// OPEN_CG_CAD_VPS_* variables point at a reachable sshd.
    #[tokio::test]
    async fn live_write_then_read_roundtrip() {
        if std::env::var("OPEN_CG_CAD_VPS_LIVE_TEST").as_deref() != Ok("1") {
            return;
        }
        let dir = std::env::var("OPEN_CG_CAD_VPS_ALLOWED_PATHS").unwrap();
        let path = format!("{}/open-cg-cad-live-test.txt", dir.trim_end_matches('/'));
        let body = "line 1\n日本語 it's\n".repeat(2000);
        write_file(&path, &body).await.unwrap();
        assert_eq!(read_file(&path).await.unwrap(), body);
        assert!(read_file(&format!("{dir}/does-not-exist")).await.is_err());
    }
}
