//! LANClip v1 pairing on a single TCP connection. SPAKE2 and ring own all
//! cryptographic primitives. Only the public device identity crosses the link.
use super::{Event, valid_name};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use std::sync::mpsc::Sender;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::oneshot,
};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};

const LIMIT: usize = 8192;
const AAD: &[u8] = b"LANClip/1";

pub(super) struct Peer {
    pub name: String,
    pub cert: String,
}

async fn swap(socket: &mut (impl AsyncRead + AsyncWrite + Unpin), data: &[u8]) -> Result<Vec<u8>> {
    ensure!((1..=LIMIT).contains(&data.len()), "配对消息长度无效");
    socket.write_u16(data.len() as u16).await?;
    socket.write_all(data).await?;
    let length = socket.read_u16().await? as usize;
    ensure!((1..=LIMIT).contains(&length), "配对消息长度无效");
    let mut data = vec![0; length];
    socket.read_exact(&mut data).await?;
    Ok(data)
}

/// Each direction and stage has a distinct nonce under the one-attempt session key.
async fn authenticated(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    key: &LessSafeKey,
    hosting: bool,
    stage: &[u8],
    data: &[u8],
) -> Result<Vec<u8>> {
    let nonce = |side: bool| {
        let mut bytes = [0u8; 12];
        bytes[..stage.len()].copy_from_slice(stage);
        bytes[11] = if side { b'A' } else { b'B' };
        Nonce::assume_unique_for_key(bytes)
    };
    let mut sealed = data.to_vec();
    key.seal_in_place_append_tag(nonce(hosting), Aad::from(AAD), &mut sealed)
        .ok()
        .context("不能加密配对数据")?;
    let mut response = swap(socket, &sealed).await?;
    let decrypted = key
        .open_in_place(nonce(!hosting), Aad::from(AAD), &mut response)
        .ok()
        .context("配对码错误或认证失败")?;
    Ok(decrypted.to_vec())
}

/// Keep the exact DNS identity used by the clipboard mTLS listener and client.
fn valid_identity(der: &[u8]) -> bool {
    let Ok(([], certificate)) = parse_x509_certificate(der) else {
        return false;
    };
    certificate
        .subject_alternative_name()
        .ok()
        .flatten()
        .is_some_and(|names| {
            names
                .value
                .general_names
                .iter()
                .any(|n| matches!(n, GeneralName::DNSName("lanclip.local")))
        })
}

/// One deadline around the caller's entire future also bounds partial socket reads and consent.
pub(super) async fn exchange(
    socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    hosting: bool,
    pin: &str,
    name: &str,
    certificate: &[u8],
    events: &Sender<Event>,
    approve: oneshot::Receiver<()>,
) -> Result<Peer> {
    let password = Password::new(pin.as_bytes());
    let a = Identity::new(b"LANClip/1/listen");
    let b = Identity::new(b"LANClip/1/connect");
    let (session, hello) = if hosting {
        Spake2::<Ed25519Group>::start_a(&password, &a, &b)
    } else {
        Spake2::<Ed25519Group>::start_b(&password, &a, &b)
    };
    let answer = swap(socket, &hello).await?;
    let secret = session.finish(&answer).ok().context("配对会话无效")?;
    let cipher = LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, &secret)
            .ok()
            .context("配对会话无效")?,
    );
    let mine = serde_json::to_vec(&(name, STANDARD.encode(certificate)))?;
    let theirs = authenticated(socket, &cipher, hosting, b"identity", &mine).await?;
    let (name, cert): (String, String) = serde_json::from_slice(&theirs).context("设备信息无效")?;
    ensure!(valid_name(&name), "设备名称无效");
    let der = STANDARD.decode(&cert).context("证书编码无效")?;
    ensure!(
        der != certificate && valid_identity(&der),
        "证书不属于另一台 LANHub 设备"
    );

    // Hash the two exact serialized messages in A/B order, preserving older clients' JSON encoding.
    let (first, second) = if hosting {
        (&mine, &theirs)
    } else {
        (&theirs, &mine)
    };
    let transcript = Sha256::new()
        .chain_update(first)
        .chain_update(second)
        .finalize();
    events
        .send(Event::Verify {
            name: name.clone(),
            code: format!("{transcript:X}")[..12].to_owned(),
            fingerprint: format!("{:x}", Sha256::digest(&der)),
        })
        .ok()
        .context("已取消配对")?;
    approve.await.context("已取消配对")?;
    let confirmation = authenticated(socket, &cipher, hosting, b"confirm", &transcript).await?;
    ensure!(confirmation == transcript[..], "双方确认信息不匹配");
    Ok(Peer { name, cert })
}
