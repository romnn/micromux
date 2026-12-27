//! Telling connections from other machines apart from local ones.
//!
//! `tailscale serve --proxy-protocol=2` hands every connection from the tailnet to the proxy's
//! loopback listener, with a [PROXY protocol][spec] header in front of the HTTP bytes.
//!
//! [spec]: https://www.haproxy.org/download/1.8/doc/proxy-protocol.txt

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::net::TcpStream;

/// What a version 2 header starts with.
const SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";

/// Whether `stream` comes from another machine, after consuming the header that says so.
///
/// Waits for the client's first byte.
/// No HTTP client starts a request with a carriage return, so that byte already tells.
///
/// # Errors
///
/// Returns an error when the connection fails or starts with an incomplete or unknown header.
pub(crate) async fn is_from_another_machine(stream: &mut TcpStream) -> io::Result<bool> {
    let mut first = [0];
    let received = stream.peek(&mut first).await?;
    if received == 0 || !SIGNATURE.starts_with(&first) {
        return Ok(false);
    }
    skip_header(stream).await?;
    Ok(true)
}

async fn skip_header(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<()> {
    let mut signature = [0; SIGNATURE.len()];
    stream.read_exact(&mut signature).await?;
    if signature != SIGNATURE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a PROXY protocol version 2 header",
        ));
    }
    // The version, command and address family do not matter, only how many bytes of addresses
    // follow them.
    let _version_and_command = stream.read_u8().await?;
    let _address_family = stream.read_u8().await?;
    let mut addresses = vec![0; usize::from(stream.read_u16().await?)];
    stream.read_exact(&mut addresses).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    /// The header ends where its length says, so the request behind it stays intact.
    #[tokio::test]
    async fn the_header_is_consumed_exactly() -> eyre::Result<()> {
        // A TCP over IPv4 header carries 12 bytes of addresses and ports.
        let mut bytes = SIGNATURE.to_vec();
        bytes.extend([0x21, 0x11, 0, 12]);
        bytes.extend([0xff; 12]);
        bytes.extend(b"GET / HTTP/1.1\r\n");
        let mut stream = bytes.as_slice();

        skip_header(&mut stream).await?;

        assert_eq!(stream, b"GET / HTTP/1.1\r\n".as_slice());
        Ok(())
    }

    #[tokio::test]
    async fn anything_else_is_refused() {
        for bytes in [b"\r\nGET / HTTP/1.1\r\n".as_slice(), &SIGNATURE] {
            assert!(skip_header(&mut &*bytes).await.is_err(), "{bytes:?}");
        }
    }
}
