//! Négociation SOCKS5 minimale (CONNECT, sans authentification).

use std::io::{Error, ErrorKind, Result};
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const OK: u8 = 0;
pub const REFUSED: u8 = 5;

pub async fn reply<S: AsyncWrite + Unpin>(s: &mut S, code: u8) -> Result<()> {
    s.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await
}

/// Lit la demande du client et renvoie la destination voulue.
pub async fn read_request<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) -> Result<(String, u16)> {
    let refuse = |why| Err(Error::new(ErrorKind::Unsupported, why));
    let version = s.read_u8().await?;
    let mut methods = vec![0; s.read_u8().await? as usize];
    s.read_exact(&mut methods).await?;
    if version != 5 || !methods.contains(&0) {
        s.write_all(&[5, 0xff]).await?;
        return refuse("version ou méthode SOCKS");
    }
    s.write_all(&[5, 0]).await?;

    let mut head = [0; 4];
    s.read_exact(&mut head).await?;
    if head[1] != 1 {
        reply(s, 7).await?;
        return refuse("commande SOCKS");
    }
    let host = match head[3] {
        1 => Ipv4Addr::from(s.read_u32().await?).to_string(),
        4 => Ipv6Addr::from(s.read_u128().await?).to_string(),
        3 => {
            let mut name = vec![0; s.read_u8().await? as usize];
            s.read_exact(&mut name).await?;
            String::from_utf8_lossy(&name).into_owned()
        }
        _ => {
            reply(s, 8).await?;
            return refuse("adresse SOCKS");
        }
    };
    Ok((host, s.read_u16().await?))
}
