//! Private owner admission framing. Payloads never appear in diagnostics.

use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::core::r#box::DISKS_UNCLEAN;
use crate::pi::session_snapshot::{OpValues, Roots, Snapshot};

const MAX_FRAME: usize = 16 * 1024 * 1024;
const FRAME_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Intent {
    Join,
    Keep,
    /// Keep, and relay the box's Rex server to the host.
    KeepRex,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Request {
    Bootstrap {
        project: String,
        intent: Intent,
        snapshot: Snapshot,
        op_values: OpValues,
    },
    Probe {
        project: String,
        generation: String,
        roots: Roots,
    },
    Join {
        project: String,
        generation: String,
        snapshot: Snapshot,
    },
    Keep {
        project: String,
        generation: String,
        snapshot: Snapshot,
        rex: bool,
    },
    Stop {
        project: String,
        generation: String,
    },
    Leave {},
}

impl Request {
    /// Whether a client request addresses this project and owner generation.
    pub(crate) fn addresses(&self, target_project: &str, target_generation: &str) -> bool {
        match self {
            Self::Probe {
                project,
                generation,
                ..
            }
            | Self::Join {
                project,
                generation,
                ..
            }
            | Self::Keep {
                project,
                generation,
                ..
            }
            | Self::Stop {
                project,
                generation,
            } => project == target_project && generation == target_generation,
            _ => false,
        }
    }
}

/// How an owner's teardown ended.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Teardown {
    Clean,
    /// Complete, with a writable disk left unclean.
    Unclean,
    Failed,
}

impl Teardown {
    pub(crate) fn result(self) -> io::Result<()> {
        match self {
            Self::Clean => Ok(()),
            Self::Unclean => Err(io::Error::other(DISKS_UNCLEAN)),
            Self::Failed => Err(io::Error::other("teardown-failed")),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Reply {
    Starting {},
    Compatible {},
    Admitted {
        name: String,
        generation: String,
    },
    Kept {
        name: String,
        generation: String,
        rex: Option<crate::pi::rex::Status>,
    },
    Left {},
    Draining {
        generation: String,
    },
    Stopping {
        generation: String,
    },
    Stopped {
        generation: String,
        teardown: Teardown,
    },
    Ended {
        generation: String,
        reason: String,
        teardown: Teardown,
    },
    Error {
        reason: String,
        fields: Vec<String>,
    },
    /// The owner's box start was refused as `spec` or `login`: the reason
    /// token and the detail `box up`'s `refused` line would carry.
    Refused {
        reason: String,
        detail: String,
    },
}

impl Reply {
    /// An error reply that names only its reason token.
    pub(crate) fn error(reason: impl Into<String>) -> Self {
        Self::Error {
            reason: reason.into(),
            fields: vec![],
        }
    }
}

/// One [`Request`] or [`Reply`] on the wire.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<T> {
    version: u8,
    message: T,
}

fn protocol(kind: io::ErrorKind) -> io::Error {
    io::Error::new(kind, "session-protocol")
}

fn io_protocol(error: io::Error) -> io::Error {
    protocol(error.kind())
}

fn encode<T: Serialize>(message: T) -> io::Result<Vec<u8>> {
    let frame = Frame {
        version: 1,
        message,
    };
    let body = serde_json::to_vec(&frame).map_err(|_| protocol(io::ErrorKind::InvalidData))?;
    if body.is_empty() || body.len() > MAX_FRAME {
        return Err(protocol(io::ErrorKind::InvalidData));
    }
    Ok(body)
}

fn decode<T: DeserializeOwned>(body: &[u8]) -> io::Result<T> {
    match serde_json::from_slice(body) {
        Ok(Frame {
            version: 1,
            message,
        }) => Ok(message),
        _ => Err(protocol(io::ErrorKind::InvalidData)),
    }
}

pub(crate) async fn read<T: DeserializeOwned>(
    stream: &mut (impl AsyncRead + Unpin),
    idle: bool,
) -> io::Result<T> {
    let mut length = [0u8; 4];
    if idle {
        stream.read_exact(&mut length[..1]).await.map_err(|error| {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                protocol(io::ErrorKind::ConnectionAborted)
            } else {
                io_protocol(error)
            }
        })?;
    }
    let body = tokio::time::timeout(FRAME_TIMEOUT, async {
        stream
            .read_exact(&mut length[usize::from(idle)..])
            .await
            .map_err(io_protocol)?;
        let length = u32::from_be_bytes(length) as usize;
        if length == 0 || length > MAX_FRAME {
            return Err(protocol(io::ErrorKind::InvalidData));
        }
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.map_err(io_protocol)?;
        Ok(body)
    })
    .await
    .map_err(|_| protocol(io::ErrorKind::TimedOut))??;
    decode(&body)
}

pub(crate) async fn write<T: Serialize>(
    stream: &mut (impl AsyncWrite + Unpin),
    message: T,
) -> io::Result<()> {
    let body = encode(message)?;
    let length = (body.len() as u32).to_be_bytes();
    tokio::time::timeout(FRAME_TIMEOUT, async {
        stream.write_all(&length).await.map_err(io_protocol)?;
        stream.write_all(&body).await.map_err(io_protocol)
    })
    .await
    .map_err(|_| protocol(io::ErrorKind::TimedOut))?
}

pub(crate) fn write_blocking<T: Serialize>(stream: &mut impl Write, message: T) -> io::Result<()> {
    let body = encode(message)?;
    let length = (body.len() as u32).to_be_bytes();
    stream.write_all(&length).map_err(io_protocol)?;
    stream.write_all(&body).map_err(io_protocol)
}

pub(crate) fn read_blocking<T: DeserializeOwned>(stream: &mut impl Read) -> io::Result<T> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).map_err(io_protocol)?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME {
        return Err(protocol(io::ErrorKind::InvalidData));
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).map_err(io_protocol)?;
    decode(&body)
}

pub(crate) fn peer(stream: &impl AsFd) -> io::Result<()> {
    let denied = |_| protocol(io::ErrorKind::PermissionDenied);
    let uid = nix::unistd::getpeereid(stream).map_err(denied)?.0.as_raw();
    if uid == nix::unistd::geteuid().as_raw() {
        Ok(())
    } else {
        Err(protocol(io::ErrorKind::PermissionDenied))
    }
}
