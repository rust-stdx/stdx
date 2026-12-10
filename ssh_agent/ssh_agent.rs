//! An async client for the SSH agent protocol.
//!
//! This crate talks to a running SSH agent over a Unix domain socket. It lists
//! the public identities held by the agent and asks the agent to sign data.
//! Private keys never leave the agent, and this crate never asks for them.
//!
//! # Example
//!
//! ```no_run
//! # #[cfg(unix)]
//! # async fn example() -> Result<(), ssh_agent::Error> {
//! use ssh_agent::{Agent, SignOptions};
//!
//! let mut agent = Agent::connect("/run/user/1000/ssh-agent.socket").await?;
//!
//! for key in agent.list_keys().await? {
//!     println!("{} {}", key.fingerprint_openssh(), key.comment_lossy());
//! }
//!
//! let identities = agent.list_keys().await?;
//! let key = identities
//!     .iter()
//!     .find(|key| key.comment_str().is_some_and(|comment| comment.contains("work")))
//!     .ok_or(ssh_agent::Error::AgentFailure)?;
//!
//! // RSA keys use rsa-sha2-512 by default.
//! let signature = agent.sign_with_options(key, b"data to sign", SignOptions::default()).await?;
//! println!("signature algorithm: {}", signature.algorithm());
//! # Ok(())
//! # }
//! ```
//!
//! # Deliberate design choices
//!
//! - **No `SSH_AUTH_SOCK` reading.** The caller chooses the socket path. This
//!   keeps environment trust decisions in the application instead of silently
//!   trusting a potentially attacker-controlled variable.
//! - **Unix only.** Windows named pipes, Pageant, Cygwin sockets, and
//!   smartcard/PKCS#11 providers are out of scope.
//! - **Async first.** The client is built on Tokio and accepts any
//!   `AsyncRead + AsyncWrite + Unpin + Send` stream, which makes testing and
//!   custom transports straightforward.
//! - **No `unsafe`.** The protocol parser is bounds checked and rejects
//!   malformed input rather than panicking.
//!
//! # Security model
//!
//! The agent protocol has no authentication or transport security. Any process
//! that can connect to the agent socket can use the keys loaded in it. This
//! crate cannot change that. Applications should:
//!
//! - protect the agent socket with filesystem permissions;
//! - avoid forwarding an agent to hosts they do not fully trust;
//! - prefer `ProxyJump` over agent forwarding when possible;
//! - use destination constraints and OpenSSH 10.5 or newer if forwarding is
//!   unavoidable.
//!
//! Comments returned by an agent are untrusted and are not guaranteed to be
//! unique or valid UTF-8. Use fingerprints for identity decisions.
//!
//! A malicious or compromised agent can return arbitrary signatures. The
//! [`Signature::verify`] method checks that a signature is valid for the
//! requested key and data, which is strongly recommended before publishing a
//! signature or using it as proof. Verification covers RSA, Ed25519, Ed448,
//! ECDSA P-256/P-384/P-521, ML-DSA-44/65/87, the OpenSSH
//! `ssh-mldsa44-ed25519` and `ssh-mldsa87-p384` composites, and FIDO
//! `sk-ssh-ed25519` / `sk-ecdsa-sha2-nistp256` signatures, including the
//! public key inside OpenSSH certificates. It does not validate certificate
//! chains, principals, or validity periods, and it does not verify FIDO
//! attestation.
//!
//! # Protocol behavior
//!
//! - Frames are capped at 256 KiB by default, matching OpenSSH. The limit is
//!   configurable through [`Agent::set_max_frame_len`] or
//!   [`AgentBuilder::max_frame_len`]. Large post-quantum identity lists may
//!   need a larger limit.
//! - The identities list is capped at 2048 entries by default, matching
//!   OpenSSH, and is also bounded by the response size before allocation.
//! - RSA signatures request `rsa-sha2-512` by default. If an agent ignores the
//!   flag and returns `ssh-rsa` (SHA-1), the request fails with
//!   [`Error::AlgorithmMismatch`]. SHA-1 must be selected explicitly.
//! - Unknown and future key algorithms are preserved as opaque key blobs and
//!   represented by [`KeyAlgorithm::Unknown`] / [`SignatureAlgorithm::Unknown`].
//! - Comments are returned as raw bytes because agents do not always emit
//!   valid UTF-8.
//! - A protocol error, short read, or timeout marks the connection unusable.
//!   Reconnect rather than trying to resynchronize. Cancelling a future while a
//!   request is in flight also marks the connection unusable, because the reply
//!   may still arrive later.
//!
//! # Compatibility
//!
//! The client is tested against OpenSSH's `ssh-agent` with plain and
//! certificate RSA/Ed25519 identities. It should also work with other agents
//! that implement RFC 9987, including gpg-agent's SSH support, 1Password,
//! Bitwarden, and Secretive. Some agents ignore the RSA SHA-2 flags and always
//! return `ssh-rsa`; those agents need [`RsaHash::Sha1`] explicitly, and the
//! resulting signatures are rejected by modern SSH servers.
//!
//! FIDO/security-key signatures preserve their flags and counter, but their
//! verification only checks the underlying Ed25519/ECDSA signature. It does not
//! prove user presence, user verification, or attestation; callers must apply
//! their own policy to those fields.
//!
//! Plain ML-DSA uses the `ssh-mldsa-44`, `ssh-mldsa-65`, and `ssh-mldsa-87`
//! names. The composite names implemented here are the registered
//! `ssh-mldsa44-ed25519` and `ssh-mldsa87-p384`. Ed448 uses RFC 8709 key and
//! signature formats; support depends on the agent actually exposing Ed448
//! keys.
//!
//! # Panics
//!
//! The library does not panic on malformed agent input. Callers must still
//! handle all returned [`Error`] values.

#![forbid(unsafe_code)]

extern crate alloc;

mod agent;
mod error;
mod identity;
pub mod protocol;
mod signature;

#[cfg(unix)]
pub use self::agent::AgentBuilder;
pub use self::{
    agent::{Agent, AgentSigner, AsyncStream, ExtensionReply, RsaHash, SignOptions},
    error::{Error, ProtocolError, Result},
    identity::{Identity, KeyAlgorithm},
    signature::{Signature, SignatureAlgorithm},
};
