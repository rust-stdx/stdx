//! Async SSH agent client and request/response handling.

use alloc::{string::String, vec::Vec};
use core::{cell::Cell, fmt, time::Duration};
#[cfg(unix)]
use std::path::{Path, PathBuf};

#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};
use zeroize::Zeroizing;

use crate::{
    error::{Error, ProtocolError, Result},
    identity::{Identity, KeyAlgorithm, parse_identities},
    protocol::{
        DEFAULT_MAX_FRAME_LEN, DEFAULT_MAX_IDENTITIES, HARD_MAX_FRAME_LEN, MessageType, Reader, SSH_AGENT_RSA_SHA2_256,
        SSH_AGENT_RSA_SHA2_512, SSH_AGENTC_EXTENSION, SSH_AGENTC_LOCK, SSH_AGENTC_REMOVE_ALL_IDENTITIES,
        SSH_AGENTC_REMOVE_IDENTITY, SSH_AGENTC_REQUEST_IDENTITIES, SSH_AGENTC_SIGN_REQUEST, SSH_AGENTC_UNLOCK,
        encode_string, validate_extension_name,
    },
    signature::{Signature, parse_sign_response, validate_algorithm},
};

/// A byte stream that can carry SSH agent frames.
///
/// This is implemented for every `AsyncRead + AsyncWrite + Unpin + Send` type,
/// so tests can use `tokio::io::duplex` and applications can wrap TCP streams,
/// in-memory pipes, or other transports.
pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T> AsyncStream for T where T: AsyncRead + AsyncWrite + Unpin + Send {}

/// Builder for a Unix-socket [`Agent`] connection.
///
/// The builder defers validation until [`Self::connect`], so invalid limits are
/// reported before any socket connection is attempted.
#[cfg(unix)]
pub struct AgentBuilder {
    path: PathBuf,
    max_frame_len: usize,
    max_identities: usize,
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
}

#[cfg(unix)]
impl AgentBuilder {
    /// Creates a builder for the agent socket at `path`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            max_frame_len: DEFAULT_MAX_FRAME_LEN,
            max_identities: DEFAULT_MAX_IDENTITIES,
            timeout: None,
            connect_timeout: None,
        }
    }

    /// Sets the maximum accepted frame length, including the type byte.
    pub fn max_frame_len(mut self, max_frame_len: usize) -> Self {
        self.max_frame_len = max_frame_len;
        self
    }

    /// Sets the maximum number of identities accepted from the agent.
    pub fn max_identities(mut self, max_identities: usize) -> Self {
        self.max_identities = max_identities;
        self
    }

    /// Sets the timeout applied to each request read/write.
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets a timeout for establishing the socket connection.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    /// Connects and returns the configured agent.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] for invalid limits,
    /// [`Error::Timeout`] if the connection attempt exceeds the configured
    /// timeout, and [`Error::Io`] for socket errors.
    pub async fn connect(self) -> Result<Agent<UnixStream>> {
        if self.max_frame_len == 0 || self.max_frame_len > HARD_MAX_FRAME_LEN {
            return Err(Error::InvalidInput("invalid maximum frame length"));
        }
        if self.max_identities == 0 {
            return Err(Error::InvalidInput("maximum identities must be non-zero"));
        }

        let connect = UnixStream::connect(&self.path);
        let stream = match self.connect_timeout {
            Some(duration) => match timeout(duration, connect).await {
                Ok(result) => result?,
                Err(_) => return Err(Error::Timeout),
            },
            None => connect.await?,
        };

        let mut agent = Agent::with_stream(stream);
        agent.set_max_frame_len(self.max_frame_len)?;
        agent.set_max_identities(self.max_identities)?;
        agent.set_timeout(self.timeout);
        Ok(agent)
    }
}

/// The RSA hash to request for RSA signatures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RsaHash {
    /// Request `rsa-sha2-256`.
    Sha256,
    /// Request `rsa-sha2-512`.
    ///
    /// This is the default. It is the strongest hash commonly supported by
    /// OpenSSH agents.
    #[default]
    Sha512,
    /// Request the legacy `ssh-rsa` (SHA-1) signature.
    ///
    /// Modern SSH servers reject SHA-1 signatures. Use this only for agents
    /// that cannot produce SHA-2 signatures, and expect interoperability
    /// problems.
    Sha1,
}

/// Options for [`Agent::sign_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SignOptions {
    /// The RSA hash to request. Ignored for non-RSA keys.
    pub rsa_hash: RsaHash,
    /// Accept a signature whose algorithm does not match the requested key and
    /// flags.
    ///
    /// This exists only for agents that return non-conforming algorithms. The
    /// resulting signature may be unusable for SSH authentication or other
    /// protocols. Prefer leaving this `false`.
    pub allow_algorithm_mismatch: bool,
}

/// The result of a successful extension request.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExtensionReply {
    /// The agent returned `SSH_AGENT_SUCCESS`.
    Success,
    /// The agent returned `SSH_AGENT_EXTENSION_RESPONSE`.
    Response {
        /// The extension name echoed by the agent.
        name: String,
        /// Extension-specific response bytes.
        contents: Vec<u8>,
    },
}

impl fmt::Debug for ExtensionReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Success => f.write_str("Success"),
            Self::Response {
                name,
                contents,
            } => f
                .debug_struct("Response")
                .field("name", name)
                .field("contents_len", &contents.len())
                .finish(),
        }
    }
}

/// An async client for a running SSH agent.
///
/// The client owns one connection. Requests are serialized by the mutable
/// borrow of [`Agent`]; use [`AgentSigner`] when a `Send + Sync` signer is
/// needed.
pub struct Agent<S: AsyncStream> {
    stream: S,
    frame: Vec<u8>,
    max_frame_len: usize,
    max_identities: usize,
    timeout: Option<Duration>,
    dead: Cell<bool>,
}

#[cfg(unix)]
impl Agent<UnixStream> {
    /// Connects to an SSH agent listening on a Unix domain socket.
    ///
    /// The caller is responsible for choosing the path. This crate deliberately
    /// does not read `SSH_AUTH_SOCK` on the caller's behalf, so applications
    /// can apply their own trust policy to the environment.
    ///
    /// Use [`AgentBuilder`] when custom frame limits, identity limits,
    /// connection timeouts, or I/O timeouts are needed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the socket cannot be connected.
    pub async fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let stream = UnixStream::connect(path).await?;
        Ok(Self::with_stream(stream))
    }
}

impl<S: AsyncStream> Agent<S> {
    /// Wraps an existing stream in an agent client.
    ///
    /// This is useful for tests and for transports other than Unix domain
    /// sockets. The caller is responsible for authenticating the stream.
    pub fn with_stream(stream: S) -> Self {
        Self {
            stream,
            frame: Vec::with_capacity(1024),
            max_frame_len: DEFAULT_MAX_FRAME_LEN,
            max_identities: DEFAULT_MAX_IDENTITIES,
            timeout: None,
            dead: Cell::new(false),
        }
    }

    /// Returns `true` while the connection can still be used.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        !self.dead.get()
    }

    /// Sets the maximum accepted frame length, including the type byte.
    ///
    /// The default is [`DEFAULT_MAX_FRAME_LEN`] (256 KiB), matching OpenSSH.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if `max_frame_len` is zero or greater
    /// than [`HARD_MAX_FRAME_LEN`].
    pub fn set_max_frame_len(&mut self, max_frame_len: usize) -> Result<()> {
        if max_frame_len == 0 || max_frame_len > HARD_MAX_FRAME_LEN {
            return Err(Error::InvalidInput("invalid maximum frame length"));
        }
        self.max_frame_len = max_frame_len;
        Ok(())
    }

    /// Sets the maximum number of identities accepted from the agent.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidInput`] if `max_identities` is zero.
    pub fn set_max_identities(&mut self, max_identities: usize) -> Result<()> {
        if max_identities == 0 {
            return Err(Error::InvalidInput("maximum identities must be non-zero"));
        }
        self.max_identities = max_identities;
        Ok(())
    }

    /// Sets a timeout applied to each individual read and write.
    ///
    /// The default is no timeout. For interactive keys, a signing request may
    /// wait for a confirmation dialog or a FIDO touch, so avoid setting a
    /// short timeout globally. A timed-out connection is marked unusable
    /// because the protocol stream may be desynchronized.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }

    /// Requests the list of public identities held by the agent.
    ///
    /// # Errors
    ///
    /// Returns [`Error::AgentFailure`] if the agent refuses the request,
    /// [`Error::UnexpectedResponse`] if it returns the wrong message type, and
    /// [`Error::Protocol`] for malformed responses.
    pub async fn list_keys(&mut self) -> Result<Vec<Identity>> {
        self.write_frame(&[SSH_AGENTC_REQUEST_IDENTITIES]).await?;
        let message_type = self.read_frame().await?;
        match message_type {
            MessageType::IdentitiesAnswer => {
                let parsed = parse_identities(self.body(), self.max_identities);
                match parsed {
                    Ok(identities) => Ok(identities),
                    Err(error) => {
                        self.dead.set(true);
                        Err(error.into())
                    }
                }
            }
            MessageType::Failure => Err(Error::AgentFailure),
            other => {
                self.dead.set(true);
                Err(Error::UnexpectedResponse {
                    expected: "SSH_AGENT_IDENTITIES_ANSWER",
                    got: other,
                })
            }
        }
    }

    /// Signs `data` with `identity` using the default options.
    ///
    /// For RSA keys this requests `rsa-sha2-512`. The signature is returned
    /// unverified; call [`Signature::verify`] when the signature will be
    /// published or otherwise relied upon.
    ///
    /// # Errors
    ///
    /// See [`Self::sign_with_options`].
    pub async fn sign(&mut self, identity: &Identity, data: &[u8]) -> Result<Signature> {
        self.sign_with_options(identity, data, SignOptions::default()).await
    }

    /// Signs `data` with `identity`.
    ///
    /// The returned signature algorithm is checked against the requested key
    /// and flags. An agent that silently ignores RSA SHA-2 flags and returns
    /// `ssh-rsa` produces [`Error::AlgorithmMismatch`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::AgentFailure`] if the agent refuses to sign (for
    /// example, the key is not loaded, the agent is locked, the user denied a
    /// confirmation prompt, or a destination constraint rejected the request).
    pub async fn sign_with_options(
        &mut self,
        identity: &Identity,
        data: &[u8],
        options: SignOptions,
    ) -> Result<Signature> {
        let flags = signature_flags(identity.algorithm(), options.rsa_hash)?;
        self.write_sign_request(identity.key_blob(), data, flags).await?;

        let message_type = self.read_frame().await?;
        match message_type {
            MessageType::SignResponse => {
                let parsed = parse_sign_response(self.body());
                let signature = match parsed {
                    Ok(signature) => signature,
                    Err(error) => {
                        self.dead.set(true);
                        return Err(error.into());
                    }
                };
                if let Err(error) = validate_algorithm(
                    identity.algorithm(),
                    flags,
                    signature.algorithm(),
                    options.allow_algorithm_mismatch,
                ) {
                    self.dead.set(true);
                    return Err(error);
                }
                Ok(signature)
            }
            MessageType::Failure => Err(Error::AgentFailure),
            other => {
                self.dead.set(true);
                Err(Error::UnexpectedResponse {
                    expected: "SSH_AGENT_SIGN_RESPONSE",
                    got: other,
                })
            }
        }
    }

    /// Sends a generic agent extension request.
    ///
    /// `contents` is the raw remainder of the extension request. It is not
    /// length-prefixed by this method; use [`crate::protocol::encode_string`]
    /// or the typed helpers for structured extensions.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ExtensionUnsupported`] when the agent replies
    /// `SSH_AGENT_FAILURE`, and [`Error::ExtensionFailure`] when it replies
    /// `SSH_AGENT_EXTENSION_FAILURE`.
    pub async fn extension(&mut self, name: &str, contents: &[u8]) -> Result<ExtensionReply> {
        validate_extension_name(name).map_err(Error::Protocol)?;
        let mut request = Vec::new();
        request.push(SSH_AGENTC_EXTENSION);
        encode_string(&mut request, name.as_bytes()).map_err(Error::Protocol)?;
        request.extend_from_slice(contents);
        self.write_frame(&request).await?;

        let message_type = self.read_frame().await?;
        match message_type {
            MessageType::Success => Ok(ExtensionReply::Success),
            MessageType::ExtensionResponse => {
                let parsed = parse_extension_response(self.body(), name);
                match parsed {
                    Ok(reply) => Ok(reply),
                    Err(error) => {
                        self.dead.set(true);
                        Err(error.into())
                    }
                }
            }
            MessageType::Failure => Err(Error::ExtensionUnsupported),
            MessageType::ExtensionFailure => Err(Error::ExtensionFailure),
            other => {
                self.dead.set(true);
                Err(Error::UnexpectedResponse {
                    expected: "SSH_AGENT_SUCCESS or SSH_AGENT_EXTENSION_RESPONSE",
                    got: other,
                })
            }
        }
    }

    /// Queries the extension names supported by the agent.
    ///
    /// OpenSSH replies with repeated strings rather than a count. Older agents
    /// may return `SSH_AGENT_FAILURE`; that is reported as
    /// [`Error::ExtensionUnsupported`].
    pub async fn query_extensions(&mut self) -> Result<Vec<String>> {
        match self.extension("query", &[]).await? {
            ExtensionReply::Success => Ok(Vec::new()),
            ExtensionReply::Response {
                contents, ..
            } => {
                let parsed = parse_extension_list(&contents);
                match parsed {
                    Ok(names) => Ok(names),
                    Err(error) => {
                        self.dead.set(true);
                        Err(error.into())
                    }
                }
            }
        }
    }

    /// Binds this agent connection to an authenticated SSH session.
    ///
    /// This is the OpenSSH `session-bind@openssh.com` extension. It must be
    /// the first message on a forwarded-agent connection. The caller supplies
    /// the server host key, the SSH session identifier, and the server's
    /// signature over the session identifier. The agent verifies the
    /// signature.
    ///
    /// Destination-constrained keys are only visible and usable on connections
    /// that have been bound correctly.
    pub async fn session_bind(
        &mut self,
        host_key: &[u8],
        session_id: &[u8],
        signature: &[u8],
        forwarding: bool,
    ) -> Result<()> {
        let mut contents = Vec::new();
        encode_string(&mut contents, host_key).map_err(Error::Protocol)?;
        encode_string(&mut contents, session_id).map_err(Error::Protocol)?;
        encode_string(&mut contents, signature).map_err(Error::Protocol)?;
        contents.push(u8::from(forwarding));

        match self.extension("session-bind@openssh.com", &contents).await? {
            ExtensionReply::Success => Ok(()),
            ExtensionReply::Response {
                ..
            } => {
                self.dead.set(true);
                Err(Error::UnexpectedResponse {
                    expected: "SSH_AGENT_SUCCESS",
                    got: MessageType::ExtensionResponse,
                })
            }
        }
    }

    /// Removes one identity from the agent.
    pub async fn remove_identity(&mut self, identity: &Identity) -> Result<()> {
        let mut request = Vec::new();
        request.push(SSH_AGENTC_REMOVE_IDENTITY);
        encode_string(&mut request, identity.key_blob()).map_err(Error::Protocol)?;
        self.write_frame(&request).await?;
        self.expect_success("SSH_AGENT_SUCCESS").await
    }

    /// Removes all identities from the agent.
    ///
    /// This is destructive: it clears every key held by the agent. Use it only
    /// when that is the intended operation.
    pub async fn remove_all_identities(&mut self) -> Result<()> {
        self.write_frame(&[SSH_AGENTC_REMOVE_ALL_IDENTITIES]).await?;
        self.expect_success("SSH_AGENT_SUCCESS").await
    }

    /// Locks the agent with a passphrase.
    ///
    /// The passphrase is zeroized from the local request buffer after it is
    /// written. The agent may delay responses to unlock attempts; avoid a short
    /// timeout for this operation.
    pub async fn lock(&mut self, passphrase: &[u8]) -> Result<()> {
        self.lock_or_unlock(SSH_AGENTC_LOCK, passphrase).await
    }

    /// Unlocks a locked agent.
    ///
    /// The passphrase is zeroized from the local request buffer after it is
    /// written.
    pub async fn unlock(&mut self, passphrase: &[u8]) -> Result<()> {
        self.lock_or_unlock(SSH_AGENTC_UNLOCK, passphrase).await
    }

    async fn lock_or_unlock(&mut self, message_type: u8, passphrase: &[u8]) -> Result<()> {
        let mut request = Zeroizing::new(Vec::new());
        request.push(message_type);
        if let Err(error) = encode_string(&mut request, passphrase) {
            return Err(error.into());
        }
        self.write_frame(&request).await?;
        self.expect_success("SSH_AGENT_SUCCESS").await
    }

    async fn expect_success(&mut self, expected: &'static str) -> Result<()> {
        match self.read_frame().await? {
            MessageType::Success => Ok(()),
            MessageType::Failure => Err(Error::AgentFailure),
            other => {
                self.dead.set(true);
                Err(Error::UnexpectedResponse {
                    expected,
                    got: other,
                })
            }
        }
    }

    fn body(&self) -> &[u8] {
        self.frame.get(1..).unwrap_or_default()
    }

    async fn read_frame(&mut self) -> Result<MessageType> {
        if self.dead.get() {
            return Err(Error::ConnectionClosed);
        }

        let mut header = [0u8; 4];
        self.read_exact(&mut header).await?;
        let length = u32::from_be_bytes(header) as usize;
        if length == 0 {
            self.dead.set(true);
            return Err(ProtocolError::ZeroLength.into());
        }
        if length > self.max_frame_len {
            self.dead.set(true);
            return Err(Error::FrameTooLarge {
                limit: self.max_frame_len,
            });
        }

        let mut frame = core::mem::take(&mut self.frame);
        frame.clear();
        frame.resize(length, 0);
        self.read_exact(&mut frame).await?;
        self.frame = frame;
        let Some(message_type) = self.frame.first().copied() else {
            self.dead.set(true);
            return Err(ProtocolError::Truncated.into());
        };
        Ok(MessageType::from_byte(message_type))
    }

    async fn read_exact(&mut self, buffer: &mut [u8]) -> Result<()> {
        if self.dead.get() {
            return Err(Error::ConnectionClosed);
        }
        let mut guard = CancellationGuard {
            dead: &self.dead,
            armed: true,
        };
        let result = match self.timeout {
            Some(duration) => match timeout(duration, self.stream.read_exact(buffer)).await {
                Ok(result) => result.map(|_| ()).map_err(Error::Io),
                Err(_) => Err(Error::Timeout),
            },
            None => self.stream.read_exact(buffer).await.map(|_| ()).map_err(Error::Io),
        };
        if result.is_ok() {
            guard.armed = false;
        }
        result
    }

    async fn write_all(&mut self, buffer: &[u8]) -> Result<()> {
        if self.dead.get() {
            return Err(Error::ConnectionClosed);
        }
        let mut guard = CancellationGuard {
            dead: &self.dead,
            armed: true,
        };
        let result = match self.timeout {
            Some(duration) => match timeout(duration, self.stream.write_all(buffer)).await {
                Ok(result) => result.map_err(Error::Io),
                Err(_) => Err(Error::Timeout),
            },
            None => self.stream.write_all(buffer).await.map_err(Error::Io),
        };
        if result.is_ok() {
            guard.armed = false;
        }
        result
    }

    async fn write_frame(&mut self, body: &[u8]) -> Result<()> {
        if body.is_empty() {
            return Err(Error::InvalidInput("empty request"));
        }
        if body.len() > self.max_frame_len {
            return Err(Error::RequestTooLarge);
        }
        let length = u32::try_from(body.len()).map_err(|_| Error::RequestTooLarge)?;
        let header = length.to_be_bytes();
        self.write_all(&header).await?;
        self.write_all(body).await
    }

    async fn write_sign_request(&mut self, key_blob: &[u8], data: &[u8], flags: u32) -> Result<()> {
        let key_len = u32::try_from(key_blob.len()).map_err(|_| Error::RequestTooLarge)?;
        let data_len = u32::try_from(data.len()).map_err(|_| Error::RequestTooLarge)?;
        let total = 1usize
            .checked_add(4)
            .and_then(|value| value.checked_add(key_blob.len()))
            .and_then(|value| value.checked_add(4))
            .and_then(|value| value.checked_add(data.len()))
            .and_then(|value| value.checked_add(4))
            .ok_or(Error::RequestTooLarge)?;
        if total > self.max_frame_len {
            return Err(Error::RequestTooLarge);
        }
        let total = u32::try_from(total).map_err(|_| Error::RequestTooLarge)?;

        self.write_all(&total.to_be_bytes()).await?;
        self.write_all(&[SSH_AGENTC_SIGN_REQUEST]).await?;
        self.write_all(&key_len.to_be_bytes()).await?;
        self.write_all(key_blob).await?;
        self.write_all(&data_len.to_be_bytes()).await?;
        self.write_all(data).await?;
        self.write_all(&flags.to_be_bytes()).await
    }
}

struct CancellationGuard<'a> {
    dead: &'a Cell<bool>,
    armed: bool,
}

impl Drop for CancellationGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.dead.set(true);
        }
    }
}

impl<S: AsyncStream> fmt::Debug for Agent<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Agent")
            .field("max_frame_len", &self.max_frame_len)
            .field("max_identities", &self.max_identities)
            .field("timeout", &self.timeout)
            .field("usable", &self.is_usable())
            .finish()
    }
}

/// A `Send + Sync` signer backed by an [`Agent`].
///
/// Each call locks the underlying agent connection. A signing request may wait
/// for user confirmation or a FIDO touch, so other callers block until that
/// request completes.
pub struct AgentSigner<S: AsyncStream> {
    agent: tokio::sync::Mutex<Agent<S>>,
    identity: Identity,
    options: SignOptions,
}

impl<S: AsyncStream> AgentSigner<S> {
    /// Creates a signer for `identity`.
    pub fn new(agent: Agent<S>, identity: Identity, options: SignOptions) -> Self {
        Self {
            agent: tokio::sync::Mutex::new(agent),
            identity,
            options,
        }
    }

    /// Signs `data`.
    ///
    /// # Errors
    ///
    /// See [`Agent::sign_with_options`].
    pub async fn sign(&self, data: &[u8]) -> Result<Signature> {
        let mut agent = self.agent.lock().await;
        agent.sign_with_options(&self.identity, data, self.options).await
    }

    /// Returns the identity used by this signer.
    #[must_use]
    pub fn identity(&self) -> &Identity {
        &self.identity
    }
}

impl<S: AsyncStream> fmt::Debug for AgentSigner<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentSigner")
            .field("identity", &self.identity)
            .field("options", &self.options)
            .finish()
    }
}

fn signature_flags(key: &KeyAlgorithm, rsa_hash: RsaHash) -> Result<u32> {
    if key.is_rsa() {
        Ok(match rsa_hash {
            RsaHash::Sha256 => SSH_AGENT_RSA_SHA2_256,
            RsaHash::Sha512 => SSH_AGENT_RSA_SHA2_512,
            RsaHash::Sha1 => 0,
        })
    } else {
        Ok(0)
    }
}

fn parse_extension_response(body: &[u8], expected_name: &str) -> core::result::Result<ExtensionReply, ProtocolError> {
    let mut reader = Reader::new(body);
    let name = reader.read_string()?;
    let name = core::str::from_utf8(name).map_err(|_| ProtocolError::InvalidUtf8("extension name"))?;
    validate_extension_name(name)?;
    if name != expected_name {
        return Err(ProtocolError::UnexpectedExtensionName);
    }
    let contents = body
        .get(body.len() - reader.remaining()..)
        .ok_or(ProtocolError::Truncated)?
        .to_vec();
    Ok(ExtensionReply::Response {
        name: String::from(name),
        contents,
    })
}

fn parse_extension_list(contents: &[u8]) -> core::result::Result<Vec<String>, ProtocolError> {
    let mut reader = Reader::new(contents);
    let mut names = Vec::new();
    while !reader.is_empty() {
        if names.len() >= 64 {
            return Err(ProtocolError::TooManyExtensions);
        }
        let name = reader.read_string()?;
        let name = core::str::from_utf8(name).map_err(|_| ProtocolError::InvalidUtf8("extension name"))?;
        validate_extension_name(name)?;
        names.push(String::from(name));
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;

    use super::*;
    use crate::{protocol::encode_string, signature::SignatureAlgorithm};

    fn key_blob(algorithm: &str, tail: &[u8]) -> Vec<u8> {
        let mut blob = Vec::new();
        encode_string(&mut blob, algorithm.as_bytes()).unwrap();
        blob.extend_from_slice(tail);
        blob
    }

    fn signature_blob(algorithm: &str, signature: &[u8]) -> Vec<u8> {
        let mut blob = Vec::new();
        encode_string(&mut blob, algorithm.as_bytes()).unwrap();
        encode_string(&mut blob, signature).unwrap();
        blob
    }

    fn frame(message_type: u8, body: &[u8]) -> Vec<u8> {
        let length = 1 + body.len();
        let mut frame = Vec::with_capacity(4 + length);
        frame.extend_from_slice(&(length as u32).to_be_bytes());
        frame.push(message_type);
        frame.extend_from_slice(body);
        frame
    }

    async fn read_request(stream: &mut DuplexStream) -> Vec<u8> {
        let mut header = [0u8; 4];
        stream.read_exact(&mut header).await.unwrap();
        let length = u32::from_be_bytes(header) as usize;
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body).await.unwrap();
        body
    }

    async fn write_response(stream: &mut DuplexStream, response: &[u8]) {
        stream.write_all(response).await.unwrap();
        stream.flush().await.unwrap();
    }

    #[tokio::test]
    async fn lists_identities() {
        let (client, mut server) = tokio::io::duplex(4096);
        let response = {
            let mut body = Vec::new();
            body.extend_from_slice(&1u32.to_be_bytes());
            encode_string(&mut body, &key_blob("ssh-ed25519", &[7; 32])).unwrap();
            encode_string(&mut body, b"work key").unwrap();
            frame(crate::protocol::SSH_AGENT_IDENTITIES_ANSWER, &body)
        };
        let task = tokio::spawn(async move {
            let request = read_request(&mut server).await;
            assert_eq!(request, vec![SSH_AGENTC_REQUEST_IDENTITIES]);
            write_response(&mut server, &response).await;
        });

        let mut agent = Agent::with_stream(client);
        let identities = agent.list_keys().await.unwrap();
        task.await.unwrap();
        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].algorithm(), &KeyAlgorithm::Ed25519);
        assert_eq!(identities[0].comment_str(), Some("work key"));
    }

    #[tokio::test]
    async fn sign_requests_rsa_sha512_and_returns_signature() {
        let (client, mut server) = tokio::io::duplex(4096);
        let response = {
            let mut body = Vec::new();
            encode_string(&mut body, &signature_blob("rsa-sha2-512", &[9; 256])).unwrap();
            frame(crate::protocol::SSH_AGENT_SIGN_RESPONSE, &body)
        };
        let task = tokio::spawn(async move {
            let request = read_request(&mut server).await;
            let mut reader = Reader::new(&request);
            assert_eq!(reader.read_u8().unwrap(), SSH_AGENTC_SIGN_REQUEST);
            let _key = reader.read_string().unwrap();
            assert_eq!(reader.read_string().unwrap(), b"data");
            assert_eq!(reader.read_u32().unwrap(), SSH_AGENT_RSA_SHA2_512);
            reader.finish().unwrap();
            write_response(&mut server, &response).await;
        });

        let mut agent = Agent::with_stream(client);
        let identity = Identity::new(key_blob("ssh-rsa", &[]), Vec::new()).unwrap();
        let signature = agent.sign(&identity, b"data").await.unwrap();
        task.await.unwrap();
        assert_eq!(signature.algorithm(), &SignatureAlgorithm::RsaSha512);
        assert_eq!(signature.as_bytes(), &[9; 256]);
    }

    #[tokio::test]
    async fn rejects_signature_algorithm_downgrade() {
        let (client, mut server) = tokio::io::duplex(4096);
        let response = {
            let mut body = Vec::new();
            encode_string(&mut body, &signature_blob("ssh-rsa", &[9; 256])).unwrap();
            frame(crate::protocol::SSH_AGENT_SIGN_RESPONSE, &body)
        };
        let task = tokio::spawn(async move {
            let _ = read_request(&mut server).await;
            write_response(&mut server, &response).await;
        });

        let mut agent = Agent::with_stream(client);
        let identity = Identity::new(key_blob("ssh-rsa", &[]), Vec::new()).unwrap();
        let error = agent.sign(&identity, b"data").await.unwrap_err();
        task.await.unwrap();
        assert!(matches!(error, Error::AlgorithmMismatch { .. }));
        assert!(!agent.is_usable());
    }

    #[tokio::test]
    async fn success_is_not_accepted_as_identities() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let _ = read_request(&mut server).await;
            write_response(&mut server, &frame(crate::protocol::SSH_AGENT_SUCCESS, &[])).await;
        });

        let mut agent = Agent::with_stream(client);
        let error = agent.list_keys().await.unwrap_err();
        task.await.unwrap();
        assert!(matches!(error, Error::UnexpectedResponse { .. }));
    }

    #[tokio::test]
    async fn rejects_oversized_response_before_allocating_body() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let _ = read_request(&mut server).await;
            server
                .write_all(&(DEFAULT_MAX_FRAME_LEN as u32 + 1).to_be_bytes())
                .await
                .unwrap();
        });

        let mut agent = Agent::with_stream(client);
        let error = agent.list_keys().await.unwrap_err();
        task.await.unwrap();
        assert!(matches!(error, Error::FrameTooLarge { .. }));
        assert!(!agent.is_usable());
    }

    #[tokio::test]
    async fn queries_extensions() {
        let (client, mut server) = tokio::io::duplex(4096);
        let response = {
            let mut body = Vec::new();
            encode_string(&mut body, b"query").unwrap();
            encode_string(&mut body, b"session-bind@openssh.com").unwrap();
            frame(crate::protocol::SSH_AGENT_EXTENSION_RESPONSE, &body)
        };
        let task = tokio::spawn(async move {
            let request = read_request(&mut server).await;
            assert_eq!(request[0], SSH_AGENTC_EXTENSION);
            write_response(&mut server, &response).await;
        });

        let mut agent = Agent::with_stream(client);
        let extensions = agent.query_extensions().await.unwrap();
        task.await.unwrap();
        assert_eq!(extensions, vec![String::from("session-bind@openssh.com")]);
    }

    #[tokio::test]
    async fn removes_identity() {
        let (client, mut server) = tokio::io::duplex(4096);
        let identity = Identity::new(key_blob("ssh-ed25519", &[4; 32]), Vec::new()).unwrap();
        let expected_key = identity.key_blob().to_vec();
        let task = tokio::spawn(async move {
            let request = read_request(&mut server).await;
            let mut reader = Reader::new(&request);
            assert_eq!(reader.read_u8().unwrap(), SSH_AGENTC_REMOVE_IDENTITY);
            assert_eq!(reader.read_string().unwrap(), expected_key);
            reader.finish().unwrap();
            write_response(&mut server, &frame(crate::protocol::SSH_AGENT_SUCCESS, &[])).await;
        });

        let mut agent = Agent::with_stream(client);
        agent.remove_identity(&identity).await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn removes_all_identities() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let request = read_request(&mut server).await;
            assert_eq!(request, vec![SSH_AGENTC_REMOVE_ALL_IDENTITIES]);
            write_response(&mut server, &frame(crate::protocol::SSH_AGENT_SUCCESS, &[])).await;
        });

        let mut agent = Agent::with_stream(client);
        agent.remove_all_identities().await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn locks_with_zeroized_passphrase() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let request = read_request(&mut server).await;
            let mut reader = Reader::new(&request);
            assert_eq!(reader.read_u8().unwrap(), SSH_AGENTC_LOCK);
            assert_eq!(reader.read_string().unwrap(), b"secret");
            reader.finish().unwrap();
            write_response(&mut server, &frame(crate::protocol::SSH_AGENT_SUCCESS, &[])).await;
        });

        let mut agent = Agent::with_stream(client);
        agent.lock(b"secret").await.unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn timeout_marks_connection_dead() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let _ = read_request(&mut server).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        });

        let mut agent = Agent::with_stream(client);
        agent.set_timeout(Some(Duration::from_millis(10)));
        let error = agent.list_keys().await.unwrap_err();
        assert!(matches!(error, Error::Timeout));
        assert!(!agent.is_usable());
        task.abort();
    }

    #[tokio::test]
    async fn cancellation_marks_connection_dead() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let _ = read_request(&mut server).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        });

        let mut agent = Agent::with_stream(client);
        let result = tokio::time::timeout(Duration::from_millis(10), agent.list_keys()).await;
        assert!(result.is_err());
        assert!(!agent.is_usable());
        task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn builder_rejects_invalid_limits() {
        let error = AgentBuilder::new("/nonexistent/stdx-agent.sock")
            .max_frame_len(0)
            .connect()
            .await
            .unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)));

        let error = AgentBuilder::new("/nonexistent/stdx-agent.sock")
            .max_identities(0)
            .connect()
            .await
            .unwrap_err();
        assert!(matches!(error, Error::InvalidInput(_)));
    }

    #[tokio::test]
    async fn encodes_session_bind() {
        let (client, mut server) = tokio::io::duplex(4096);
        let task = tokio::spawn(async move {
            let request = read_request(&mut server).await;
            let mut reader = Reader::new(&request);
            assert_eq!(reader.read_u8().unwrap(), SSH_AGENTC_EXTENSION);
            assert_eq!(reader.read_string().unwrap(), b"session-bind@openssh.com");
            assert_eq!(reader.read_string().unwrap(), b"host-key");
            assert_eq!(reader.read_string().unwrap(), b"session-id");
            assert_eq!(reader.read_string().unwrap(), b"signature");
            assert_eq!(reader.read_u8().unwrap(), 1);
            reader.finish().unwrap();
            write_response(&mut server, &frame(crate::protocol::SSH_AGENT_SUCCESS, &[])).await;
        });

        let mut agent = Agent::with_stream(client);
        agent
            .session_bind(b"host-key", b"session-id", b"signature", true)
            .await
            .unwrap();
        task.await.unwrap();
    }

    #[test]
    fn signer_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AgentSigner<tokio::io::DuplexStream>>();
    }

    #[tokio::test]
    async fn signer_serializes_access() {
        let (client, mut server) = tokio::io::duplex(8192);
        let response = {
            let mut body = Vec::new();
            encode_string(&mut body, &signature_blob("ssh-ed25519", &[3; 64])).unwrap();
            frame(crate::protocol::SSH_AGENT_SIGN_RESPONSE, &body)
        };
        let task = tokio::spawn(async move {
            for _ in 0..2 {
                let request = read_request(&mut server).await;
                let mut reader = Reader::new(&request);
                assert_eq!(reader.read_u8().unwrap(), SSH_AGENTC_SIGN_REQUEST);
                let _key = reader.read_string().unwrap();
                let _data = reader.read_string().unwrap();
                assert_eq!(reader.read_u32().unwrap(), 0);
                reader.finish().unwrap();
                write_response(&mut server, &response).await;
            }
        });

        let agent = Agent::with_stream(client);
        let identity = Identity::new(key_blob("ssh-ed25519", &[1; 32]), Vec::new()).unwrap();
        let signer = AgentSigner::new(agent, identity, SignOptions::default());
        let (a, b) = tokio::join!(signer.sign(b"one"), signer.sign(b"two"));
        a.unwrap();
        b.unwrap();
        task.await.unwrap();
    }
}
