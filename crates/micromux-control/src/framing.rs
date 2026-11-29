//! Newline-delimited JSON framing of the control protocol over a byte stream.

use futures::{SinkExt, StreamExt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, LinesCodec};

use crate::{ControlError, MAX_FRAME_BYTES};

pub(crate) type Framing<T> = Framed<T, LinesCodec>;

pub(crate) fn framed<T: AsyncRead + AsyncWrite>(io: T) -> Framing<T> {
    Framed::new(io, LinesCodec::new_with_max_length(MAX_FRAME_BYTES))
}

pub(crate) async fn write_message<T, M>(
    framing: &mut Framing<T>,
    message: &M,
) -> Result<(), ControlError>
where
    T: AsyncRead + AsyncWrite + Unpin,
    M: Serialize,
{
    let line = serde_json::to_string(message)?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(ControlError::FrameTooLarge);
    }
    framing.send(line).await?;
    Ok(())
}

pub(crate) async fn read_message<T, M>(framing: &mut Framing<T>) -> Result<Option<M>, ControlError>
where
    T: AsyncRead + AsyncWrite + Unpin,
    M: DeserializeOwned,
{
    match framing.next().await {
        Some(Ok(line)) => Ok(Some(serde_json::from_str(&line)?)),
        Some(Err(err)) => Err(err.into()),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::{framed, write_message};
    use crate::{ControlError, MAX_FRAME_BYTES};

    #[tokio::test]
    async fn encode_rejects_a_frame_over_the_protocol_limit() {
        let (stream, _peer) = tokio::io::duplex(64);
        let mut conn = framed(stream);
        let oversized = "x".repeat(MAX_FRAME_BYTES);

        assert_matches!(
            write_message(&mut conn, &oversized).await,
            Err(ControlError::FrameTooLarge)
        );
    }
}
