//! Bounded SFTP v3 framing over the authenticated byte stream of OpenSSH.
//! A dedicated reader and writer work with both Unix and Windows anonymous pipes.
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::{
    io::{Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc::{Receiver, SyncSender, sync_channel},
    thread,
    time::{Duration, Instant},
};

const FRAME_LIMIT: usize = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const STATUS: u8 = 101;
pub(super) const HANDLE: u8 = 102;
pub(super) const DATA: u8 = 103;
pub(super) const NAME: u8 = 104;
pub(super) const ATTRS: u8 = 105;
pub(super) const EOF: u32 = 1;
pub(super) const MISSING: u32 = 2;

/// Length-prefixed strings also encode uninterpreted file handles and payloads.
pub(super) fn string(buffer: &mut Vec<u8>, value: &[u8]) {
    buffer.extend_from_slice(&(value.len() as u32).to_be_bytes());
    buffer.extend_from_slice(value);
}

pub(super) fn number(buffer: &mut Vec<u8>, n: u32) {
    buffer.extend_from_slice(&n.to_be_bytes());
}

/// The body excludes the one-byte packet type and request sequence number.
pub(super) struct Packet {
    pub kind: u8,
    pub id: u32,
    data: Vec<u8>,
    offset: usize,
}

impl Packet {
    fn receive(reader: &mut impl Read) -> Result<Self> {
        let mut header = [0; 9];
        reader
            .read_exact(&mut header)
            .context("SSH 连接已断开，请核对主机指纹、登录权限和 SFTP 服务")?;
        let len = u32::from_be_bytes(header[..4].try_into()?) as usize;
        ensure!((5..=FRAME_LIMIT).contains(&len), "SFTP 数据包长度无效");
        let mut data = vec![0; len - 5];
        reader.read_exact(&mut data).context("SFTP 数据不完整")?;
        Ok(Self {
            kind: header[4],
            id: u32::from_be_bytes(header[5..].try_into()?),
            data,
            offset: 0,
        })
    }

    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let start = self.offset;
        let end = start.checked_add(n).context("SFTP 字段溢出")?;
        let value = self.data.get(start..end).context("SFTP 字段不完整")?;
        self.offset = end;
        Ok(value)
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into()?))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into()?))
    }

    pub fn string(&mut self) -> Result<&[u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    pub fn text(&mut self) -> Result<&str> {
        std::str::from_utf8(self.string()?).context("远端文件名不是 UTF-8")
    }

    /// Inspect a particular error without consuming it if the caller needs the full status.
    pub fn is_status(&self, code: u32) -> bool {
        self.kind == STATUS && self.data.starts_with(&code.to_be_bytes())
    }

    pub fn expect(&mut self, kind: u8) -> Result<()> {
        if self.kind == STATUS {
            match self.u32()? {
                0 if kind == STATUS => return Ok(()),
                EOF => bail!("远端文件已结束"),
                MISSING => bail!("远端路径不存在"),
                3 => bail!("SFTP 权限不足"),
                4 => bail!("SFTP 操作失败，请检查目标路径、同名冲突或可用空间"),
                8 => bail!("远端不支持该 SFTP 操作"),
                code => bail!("远端返回 SFTP 状态 {code}"),
            }
        }
        ensure!(self.kind == kind, "意外的 SFTP 响应类型");
        Ok(())
    }
}

/// Never wait on an unbounded pipe read/write in the caller. A timeout invalidates
/// this session so that a late reply cannot be mistaken for another operation.
pub(super) struct Wire {
    child: Child,
    outgoing: SyncSender<Vec<u8>>,
    incoming: Receiver<Result<Packet>>,
    next: u32,
    failed: bool,
}

impl Drop for Wire {
    fn drop(&mut self) {
        // Only the SSH process spawned for this stream is terminated. Closing its pipes
        // also wakes reader/writer threads if the peer was unresponsive.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Wire {
    pub fn start(command: &mut Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("无法启动 OpenSSH 客户端")?;
        let mut output = child.stdout.take().context("缺少 SSH 输出管道")?;
        let mut input = child.stdin.take().context("缺少 SSH 输入管道")?;
        let (send, incoming) = sync_channel(4);
        let (outgoing, receive) = sync_channel::<Vec<u8>>(1);
        let wire = Self {
            child,
            outgoing,
            incoming,
            next: 1,
            failed: false,
        };
        let errors = send.clone();
        thread::Builder::new()
            .name("sftp-read".into())
            .spawn(move || {
                loop {
                    let result = Packet::receive(&mut output);
                    let end = result.is_err();
                    if send.send(result).is_err() || end {
                        break;
                    }
                }
            })?;
        thread::Builder::new()
            .name("sftp-write".into())
            .spawn(move || {
                while let Ok(batch) = receive.recv() {
                    if let Err(err) = input.write_all(&batch) {
                        let _ = errors.send(Err(anyhow!(err).context("写入 SSH 管道失败")));
                        break;
                    }
                }
            })?;
        // INIT and VERSION carry protocol versions in place of request IDs.
        wire.outgoing
            .try_send(vec![0, 0, 0, 5, 1, 0, 0, 0, 3])
            .map_err(|_| anyhow!("SFTP 握手失败"))?;
        let reply = wire
            .incoming
            .recv_timeout(IO_TIMEOUT)
            .context("SFTP 握手超时")??;
        ensure!(reply.kind == 2 && reply.id == 3, "需要 SFTP v3 服务");
        Ok(wire)
    }

    pub fn request(&mut self, kind: u8, body: Vec<u8>) -> Result<Packet> {
        self.batch(kind, vec![body])?
            .pop()
            .context("缺少 SFTP 响应")
    }

    /// Group offset-based IO so that callers pay a single round trip for several
    /// SFTP chunks. Collect every reply before surfacing any one status error.
    pub fn batch(&mut self, kind: u8, bodies: Vec<Vec<u8>>) -> Result<Vec<Packet>> {
        ensure!(!self.failed, "SFTP 会话已关闭");
        let count = bodies.len();
        ensure!((1..=64).contains(&count), "SFTP 批次大小无效");
        let base = self.next;
        let mut buffer = Vec::with_capacity(bodies.iter().map(|b| b.len() + 9).sum());
        for body in bodies {
            ensure!(body.len() <= FRAME_LIMIT - 5, "SFTP 请求过大");
            number(&mut buffer, (body.len() + 5) as u32);
            buffer.push(kind);
            number(&mut buffer, self.next);
            self.next = self.next.wrapping_add(1);
            buffer.extend_from_slice(&body);
        }
        self.failed = true;
        self.outgoing
            .try_send(buffer)
            .map_err(|_| anyhow!("SSH 管道无法写入"))?;
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut packets = Vec::with_capacity(count);
        let mut seen = 0u64;
        for _ in 0..count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let packet = self
                .incoming
                .recv_timeout(remaining)
                .context("等待 SFTP 响应超时")??;
            let index = packet.id.wrapping_sub(base) as usize;
            ensure!(
                index < count && seen & (1u64 << index) == 0,
                "SFTP 响应编号错误"
            );
            seen |= 1u64 << index;
            packets.push(packet);
        }
        packets.sort_unstable_by_key(|p| p.id.wrapping_sub(base));
        self.failed = false;
        Ok(packets)
    }
}
