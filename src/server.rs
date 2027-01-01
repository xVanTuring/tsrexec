use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::ValueEnum;
use russh::keys::PublicKey;
use russh::server::{
    Auth, ChannelOpenHandle, Handler, Msg, PublicKeyOffer, Session, VerifiedPublicKey,
};
use russh::{Channel, ChannelId, ChannelOpenFailure, Pty, Sig};
use tailscale::Device;
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::auth::{AuthMode, key_fingerprint};
use crate::peer::PeerInfo;
use crate::session::{CommandSpec, PtyConfig, SessionCtl, map_signal, run_session};

const TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// TCP 本地端口转发（direct-tcpip，含 `ssh -L` 与 `ssh -D`）策略。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum TcpForwardMode {
    /// 允许转发到任意目标（与 OpenSSH 默认行为一致）
    #[default]
    All,
    /// 仅允许转发到本机回环地址（localhost / 127.0.0.0/8 / ::1）
    Loopback,
    /// 禁用全部 TCP 端口转发
    None,
}

impl TcpForwardMode {
    pub fn allows_host(self, host: &str) -> bool {
        match self {
            Self::All => true,
            Self::None => false,
            Self::Loopback => is_loopback_host(host),
        }
    }
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub struct SharedConfig {
    pub shell: PathBuf,
    pub auth: AuthMode,
    pub authorized_keys: HashSet<String>,
    pub allow_peers: Vec<String>,
    pub tcp_forward: TcpForwardMode,
}

pub struct SshHandler {
    shared: Arc<SharedConfig>,
    dev: Option<Device>,
    remote_addr: SocketAddr,
    peer: PeerState,
    user: Option<String>,
    channels: HashMap<ChannelId, ChannelState>,
}

enum PeerState {
    Pending,
    Resolved(Option<PeerInfo>),
}

#[derive(Default)]
struct ChannelState {
    pty: Option<PtyConfig>,
    envs: Vec<(String, String)>,
    ctl: Option<mpsc::Sender<SessionCtl>>,
}

impl SshHandler {
    pub fn new(shared: Arc<SharedConfig>, dev: Device, remote_addr: SocketAddr) -> Self {
        Self {
            shared,
            dev: Some(dev),
            remote_addr,
            peer: PeerState::Pending,
            user: None,
            channels: HashMap::new(),
        }
    }

    /// 不接入 tailnet 的本地模式，用于测试或自定义传输。
    pub fn new_local(shared: Arc<SharedConfig>, remote_addr: SocketAddr) -> Self {
        Self {
            shared,
            dev: None,
            remote_addr,
            peer: PeerState::Pending,
            user: None,
            channels: HashMap::new(),
        }
    }

    fn key_allowed(&self, key: &PublicKey) -> bool {
        self.shared.authorized_keys.contains(&key_fingerprint(key))
    }

    async fn resolve_peer(&mut self) -> Option<PeerInfo> {
        if let PeerState::Resolved(peer) = &self.peer {
            return peer.clone();
        }

        let Some(dev) = &self.dev else {
            self.peer = PeerState::Resolved(None);
            return None;
        };

        let ip = self.remote_addr.ip();
        let node = match dev.peer_by_tailnet_ip(ip).await {
            Ok(Some(node)) => Some(node),
            Ok(None) => match dev.peers_with_route(ip).await {
                Ok(nodes) => nodes.into_iter().next(),
                Err(e) => {
                    warn!(error = %e, %ip, "查询 tailnet 路由失败");
                    None
                }
            },
            Err(e) => {
                warn!(error = %e, %ip, "查询 tailnet 对端失败");
                None
            }
        };

        let peer = node.map(|node| {
            let fqdn = node.fqdn(false);
            PeerInfo {
                hostname: node.hostname,
                fqdn,
                tags: node.tags,
                ip,
            }
        });

        match &peer {
            Some(peer) => info!(%peer, "已识别 tailnet 对端"),
            None => warn!(%ip, "无法将来源 IP 映射到 tailnet 节点"),
        }

        self.peer = PeerState::Resolved(peer.clone());
        peer
    }

    async fn authorize_peer(&mut self) -> bool {
        let peer = self.resolve_peer().await;
        if self.shared.allow_peers.is_empty() {
            return true;
        }

        let allowed = match &peer {
            Some(peer) => self
                .shared
                .allow_peers
                .iter()
                .any(|pattern| peer.matches(pattern)),
            None => false,
        };

        if !allowed {
            warn!(
                remote = %self.remote_addr,
                peer = ?peer.as_ref().map(ToString::to_string),
                allow_peers = ?self.shared.allow_peers,
                "对端不在允许列表中，拒绝认证"
            );
        }

        allowed
    }

    fn peer_desc(&self) -> String {
        match &self.peer {
            PeerState::Resolved(Some(peer)) => peer.to_string(),
            _ => self.remote_addr.to_string(),
        }
    }

    fn start_channel(
        &mut self,
        channel: ChannelId,
        spec: CommandSpec,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let Some(ctx) = self.channels.get_mut(&channel) else {
            session.channel_failure(channel)?;
            return Ok(());
        };

        if ctx.ctl.is_some() {
            session.channel_failure(channel)?;
            return Ok(());
        }

        let (tx, rx) = mpsc::channel(256);
        ctx.ctl = Some(tx);
        let pty = ctx.pty.clone();
        let envs = std::mem::take(&mut ctx.envs);

        let handle = session.handle();
        let shared = self.shared.clone();
        let user = self.user.clone().unwrap_or_default();
        let peer = self.peer_desc();
        let description = match &spec {
            CommandSpec::Exec(cmd) => format!("exec: {cmd}"),
            CommandSpec::Shell => "interactive shell".to_owned(),
        };

        session.channel_success(channel)?;

        info!(
            user = %user,
            peer = %peer,
            channel = ?channel,
            pty = pty.is_some(),
            "{description}"
        );

        tokio::spawn(run_session(handle, channel, shared, spec, pty, envs, rx));
        Ok(())
    }
}

impl Handler for SshHandler {
    type Error = russh::Error;

    async fn auth_none(&mut self, user: &str) -> Result<Auth, Self::Error> {
        if self.shared.auth != AuthMode::Tailnet {
            return Ok(Auth::reject());
        }
        if !self.authorize_peer().await {
            return Ok(Auth::reject());
        }
        self.user = Some(user.to_owned());
        Ok(Auth::Accept)
    }

    async fn auth_publickey_offered(
        &mut self,
        _user: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        if self.shared.auth != AuthMode::Key {
            return Ok(Auth::reject());
        }
        if !self.key_allowed(offer.public_key) {
            return Ok(Auth::reject());
        }
        if !self.authorize_peer().await {
            return Ok(Auth::reject());
        }
        Ok(Auth::Accept)
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if self.shared.auth != AuthMode::Key {
            return Ok(Auth::reject());
        }
        if !self.key_allowed(key.public_key) {
            warn!(user = %user, remote = %self.remote_addr, "SSH 公钥不在 authorized_keys 中");
            return Ok(Auth::reject());
        }
        if !self.authorize_peer().await {
            return Ok(Auth::reject());
        }
        self.user = Some(user.to_owned());
        Ok(Auth::Accept)
    }

    async fn auth_succeeded(&mut self, _session: &mut Session) -> Result<(), Self::Error> {
        info!(
            user = %self.user.as_deref().unwrap_or("?"),
            peer = %self.peer_desc(),
            remote = %self.remote_addr,
            "SSH 认证成功"
        );
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), ChannelState::default());
        reply.accept().await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        originator_address: &str,
        originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let mode = self.shared.tcp_forward;
        if !mode.allows_host(host_to_connect) {
            warn!(
                user = %self.user.as_deref().unwrap_or("?"),
                peer = %self.peer_desc(),
                target_host = %host_to_connect,
                target_port = port_to_connect,
                ?mode,
                "拒绝 direct-tcpip 端口转发"
            );
            reply
                .reject(ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        }

        let Some(port) = u16::try_from(port_to_connect).ok().filter(|&p| p > 0) else {
            reply.reject(ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };

        let host = host_to_connect.to_owned();
        let originator = format!("{originator_address}:{originator_port}");
        let user = self.user.clone().unwrap_or_default();
        let peer = self.peer_desc();
        let channel_id = channel.id();

        // 异步建连与转发，避免阻塞 SSH 会话主循环
        tokio::spawn(async move {
            let connect_res = connect_forward_target(&host, port, mode).await;
            let mut tcp = match connect_res {
                Ok(stream) => stream,
                Err(e) => {
                    warn!(
                        user = %user,
                        peer = %peer,
                        target = %format!("{host}:{port}"),
                        originator = %originator,
                        error = %e,
                        "direct-tcpip 目标连接失败"
                    );
                    reply.reject(ChannelOpenFailure::ConnectFailed).await;
                    return;
                }
            };
            let _ = tcp.set_nodelay(true);

            info!(
                user = %user,
                peer = %peer,
                channel = ?channel_id,
                target = %format!("{host}:{port}"),
                originator = %originator,
                "direct-tcpip 端口转发已建立"
            );

            reply.accept().await;
            let mut ch_stream = channel.into_stream();
            match tokio::io::copy_bidirectional(&mut ch_stream, &mut tcp).await {
                Ok((client_to_target, target_to_client)) => {
                    debug!(
                        channel = ?channel_id,
                        target = %format!("{host}:{port}"),
                        client_to_target,
                        target_to_client,
                        "direct-tcpip 端口转发结束"
                    );
                }
                Err(e) => {
                    debug!(
                        channel = ?channel_id,
                        target = %format!("{host}:{port}"),
                        error = %e,
                        "direct-tcpip 端口转发中断"
                    );
                }
            }
        });

        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(ctx) = self.channels.get_mut(&channel) else {
            session.channel_failure(channel)?;
            return Ok(());
        };
        if ctx.ctl.is_some() {
            session.channel_failure(channel)?;
            return Ok(());
        }

        let cols = if col_width == 0 {
            80
        } else {
            col_width.min(u16::MAX as u32) as u16
        };
        let rows = if row_height == 0 {
            24
        } else {
            row_height.min(u16::MAX as u32) as u16
        };

        ctx.pty = Some(PtyConfig {
            term: term.to_owned(),
            cols,
            rows,
        });
        session.channel_success(channel)?;
        Ok(())
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        variable_name: &str,
        variable_value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let allowed = variable_name == "TERM"
            || variable_name == "COLORTERM"
            || variable_name == "LANG"
            || variable_name.starts_with("LC_");

        match (allowed, self.channels.get_mut(&channel)) {
            (true, Some(ctx)) => {
                ctx.envs.retain(|(k, _)| k != variable_name);
                ctx.envs
                    .push((variable_name.to_owned(), variable_value.to_owned()));
                session.channel_success(channel)?;
            }
            _ => session.channel_failure(channel)?,
        }
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(ctx) = self.channels.get_mut(&channel) else {
            session.channel_failure(channel)?;
            return Ok(());
        };

        let cols = if col_width == 0 {
            80
        } else {
            col_width.min(u16::MAX as u32) as u16
        };
        let rows = if row_height == 0 {
            24
        } else {
            row_height.min(u16::MAX as u32) as u16
        };

        if let Some(pty) = &mut ctx.pty {
            pty.cols = cols;
            pty.rows = rows;
        }
        if let Some(tx) = &ctx.ctl {
            let _ = tx.send(SessionCtl::WindowChange { cols, rows }).await;
        }
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.start_channel(channel, CommandSpec::Shell, session)
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let command = String::from_utf8_lossy(data).into_owned();
        self.start_channel(channel, CommandSpec::Exec(command), session)
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_failure(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.channels.get(&channel).and_then(|ctx| ctx.ctl.as_ref()) {
            let _ = tx.send(SessionCtl::Data(data.to_vec())).await;
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.channels.get(&channel).and_then(|ctx| ctx.ctl.as_ref()) {
            let _ = tx.send(SessionCtl::Eof).await;
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(ctx) = self.channels.remove(&channel)
            && let Some(tx) = ctx.ctl
        {
            let _ = tx.send(SessionCtl::Close).await;
        }
        Ok(())
    }

    async fn signal(
        &mut self,
        channel: ChannelId,
        signal: Sig,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.channels.get(&channel).and_then(|ctx| ctx.ctl.as_ref()) {
            let _ = tx.send(SessionCtl::Signal(map_signal(&signal))).await;
        }
        session.channel_success(channel)?;
        Ok(())
    }
}

async fn connect_forward_target(
    host: &str,
    port: u16,
    mode: TcpForwardMode,
) -> std::io::Result<TcpStream> {
    let trimmed = host.trim_start_matches('[').trim_end_matches(']');
    tokio::time::timeout(TCP_CONNECT_TIMEOUT, async move {
        if mode == TcpForwardMode::Loopback {
            let mut last_err = None;
            for addr in lookup_host((trimmed, port)).await? {
                if !addr.ip().is_loopback() {
                    continue;
                }
                match TcpStream::connect(addr).await {
                    Ok(stream) => return Ok(stream),
                    Err(e) => last_err = Some(e),
                }
            }
            return Err(last_err.unwrap_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "目标地址未解析到回环 IP",
                )
            }));
        }
        TcpStream::connect((trimmed, port)).await
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "连接转发目标超时"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_forward_mode_checks_loopback_hosts() {
        assert!(TcpForwardMode::All.allows_host("10.0.0.1"));
        assert!(!TcpForwardMode::None.allows_host("127.0.0.1"));
        assert!(TcpForwardMode::Loopback.allows_host("127.0.0.1"));
        assert!(TcpForwardMode::Loopback.allows_host("127.0.1.5"));
        assert!(TcpForwardMode::Loopback.allows_host("::1"));
        assert!(TcpForwardMode::Loopback.allows_host("[::1]"));
        assert!(TcpForwardMode::Loopback.allows_host("LOCALHOST"));
        assert!(!TcpForwardMode::Loopback.allows_host("192.168.1.1"));
        assert!(!TcpForwardMode::Loopback.allows_host("example.com"));
    }
}
