//! One authenticated local connection per window. Keep the first BufReader
//! alive so a queued tray activation after the snapshot is never discarded.
use super::*;
use anyhow::{Context as _, ensure};
use std::{
    env,
    io::{BufRead, BufReader, Write},
    net::{Ipv4Addr, TcpStream},
    thread,
    time::Duration,
};
const LIMIT: usize = 2 * 1024 * 1024;

pub struct Client {
    tx: async_channel::Sender<Value>,
}
pub type Events = async_channel::Receiver<Value>;

fn receive(input: &mut impl BufRead) -> anyhow::Result<Value> {
    use std::io::Read;
    let mut buf = Vec::new();
    input.take(LIMIT as u64 + 1).read_until(b'\n', &mut buf)?;
    ensure!(
        buf.len() <= LIMIT && buf.last() == Some(&b'\n'),
        "托盘已断开"
    );
    Ok(serde_json::from_slice(&buf)?)
}

fn encode(mut body: Value, token: &str) -> anyhow::Result<Vec<u8>> {
    body["token"] = json!(token);
    let mut buf = serde_json::to_vec(&body)?;
    buf.push(b'\n');
    ensure!(buf.len() <= LIMIT, "请求过大，请分批发送");
    Ok(buf)
}

impl Client {
    pub fn connected(&self) -> bool {
        !self.tx.is_closed()
    }

    pub fn disconnect(&self) {
        self.tx.close();
    }

    pub fn connect() -> anyhow::Result<(Client, Value, Events)> {
        let port = env::var("LANHUB_PORT")
            .context("请从托盘打开 LANHub")?
            .parse::<u16>()?;
        let token = env::var("LANHUB_TOKEN")?;
        ensure!(
            token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
            "窗口会话无效"
        );
        let socket = TcpStream::connect_timeout(
            &(Ipv4Addr::LOCALHOST, port).into(),
            Duration::from_secs(4),
        )?;
        socket.set_nodelay(true)?;
        socket.set_read_timeout(Some(Duration::from_secs(10)))?;
        socket.set_write_timeout(Some(Duration::from_secs(4)))?;
        let mut writer = socket.try_clone()?;
        let mut reader = BufReader::new(socket);
        writer.write_all(&encode(json!({"id":1,"op":"snapshot"}), &token)?)?;
        let first = receive(&mut reader)?;
        ensure!(
            first["id"] == 1 && first["result"].is_object(),
            "无法读取托盘状态"
        );
        reader.get_ref().set_read_timeout(None)?;
        let (tx, out) = async_channel::bounded::<Value>(32);
        let (events, rx) = async_channel::bounded(64);
        let errors = events.clone();
        thread::spawn(move || {
            while let Ok(request) = out.recv_blocking() {
                let id = request["id"].clone();
                match encode(request, &token) {
                    Ok(buf) if writer.write_all(&buf).is_err() => break,
                    Err(e) => {
                        let _ = errors.send_blocking(json!({"id":id,"error":e.to_string()}));
                    }
                    _ => (),
                }
            }
            let _ = writer.shutdown(std::net::Shutdown::Both);
        });
        thread::spawn(move || {
            while let Ok(msg) = receive(&mut reader) {
                if events.send_blocking(msg).is_err() {
                    return;
                }
            }
            let _ = events.send_blocking(json!({"event":"disconnected"}));
        });
        Ok((Self { tx }, first["result"].clone(), rx))
    }
    pub fn submit(&self, op: &str, id: u64, mut args: Value) -> bool {
        if !args.is_object() {
            args = json!({});
        }
        args["op"] = json!(op);
        args["id"] = json!(id);
        self.tx.try_send(args).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queued_action_and_chinese_paths_survive_framing() {
        let mut both = encode(json!({"result":"文档 1"}), "secret").unwrap();
        both.extend(encode(json!({"event":"open","page":"tasks"}), "secret").unwrap());
        let mut reader = BufReader::new(&both[..]);
        assert_eq!(receive(&mut reader).unwrap()["result"], "文档 1");
        assert_eq!(receive(&mut reader).unwrap()["page"], "tasks");
        assert!(receive(&mut reader).is_err());
        assert!(encode(json!({"path":"a".repeat(LIMIT)}), "secret").is_err());
    }
}
