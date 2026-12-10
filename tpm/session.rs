//! TPM authorization sessions, KDFs, and parameter encryption.

use zeroize::{Zeroize, Zeroizing};

use crate::{
    Error, Result, Tpm,
    protocol::{self, Writer},
};

pub(crate) struct Session {
    pub(crate) handle: u32,
    pub(crate) nonce_tpm: Vec<u8>,
    pub(crate) nonce_caller: Vec<u8>,
    pub(crate) key: Zeroizing<Vec<u8>>,
    pub(crate) auth_hash: u16,
    pub(crate) symmetric: protocol::SymDefObject,
    pub(crate) attrs: u8,
    pub(crate) policy_auth: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct AuthCommand {
    pub(crate) handle: u32,
    pub(crate) nonce: Vec<u8>,
    pub(crate) attrs: u8,
    pub(crate) hmac: Vec<u8>,
}

impl Session {
    pub(crate) fn start_hmac(tpm: &mut Tpm, attrs: u8, symmetric: protocol::SymDefObject) -> Result<Self> {
        Self::start(tpm, 0x00, attrs, symmetric, true)
    }

    pub(crate) fn start_unsalted_hmac(tpm: &mut Tpm, attrs: u8, symmetric: protocol::SymDefObject) -> Result<Self> {
        Self::start(tpm, 0x00, attrs, symmetric, false)
    }

    pub(crate) fn start_policy(tpm: &mut Tpm, attrs: u8, symmetric: protocol::SymDefObject) -> Result<Self> {
        Self::start(tpm, 0x01, attrs, symmetric, true)
    }

    pub(crate) fn start_trial(tpm: &mut Tpm, attrs: u8, symmetric: protocol::SymDefObject) -> Result<Self> {
        Self::start(tpm, 0x03, attrs, symmetric, true)
    }

    fn start(
        tpm: &mut Tpm,
        session_type: u8,
        attrs: u8,
        symmetric: protocol::SymDefObject,
        salted: bool,
    ) -> Result<Self> {
        let auth_hash = protocol::TPM_ALG_SHA256;
        let nonce_caller = random_bytes(32)?;
        let (salt, encrypted_salt, salt_handle) = if salted {
            crate::commands::ensure_salt_key(tpm)?;
            let (salt, encrypted_salt) = make_salt(tpm, auth_hash)?;
            let salt_handle = tpm.salt_key.as_ref().ok_or(Error::InsecureTransport)?.handle;
            (salt, encrypted_salt, salt_handle)
        } else {
            (Zeroizing::new(Vec::new()), Vec::new(), protocol::TPM_RH_NULL)
        };

        let (handle, nonce_tpm) = crate::commands::start_auth_session(
            tpm,
            salt_handle,
            protocol::TPM_RH_NULL,
            &nonce_caller,
            &encrypted_salt,
            session_type,
            symmetric,
            auth_hash,
        )?;

        let key = if salted {
            kdfa(auth_hash, &salt, b"ATH", &nonce_tpm, &nonce_caller, hash_bits(auth_hash)?)?
        } else {
            Zeroizing::new(Vec::new())
        };

        Ok(Self {
            handle,
            nonce_tpm,
            nonce_caller,
            key,
            auth_hash,
            symmetric,
            attrs,
            policy_auth: false,
        })
    }

    pub(crate) fn auth_command(&self, auth_value: &[u8], cp_hash: &[u8], attrs: u8) -> Result<AuthCommand> {
        let hmac = self.compute_hmac(auth_value, cp_hash, &self.nonce_caller, &self.nonce_tpm, attrs)?;
        Ok(AuthCommand {
            handle: self.handle,
            nonce: self.nonce_caller.clone(),
            attrs,
            hmac,
        })
    }

    pub(crate) fn verify_response(
        &mut self,
        auth_value: &[u8],
        rp_hash: &[u8],
        nonce: &[u8],
        attrs: u8,
        hmac: &[u8],
    ) -> Result<()> {
        let expected = self.compute_hmac(auth_value, rp_hash, nonce, &self.nonce_caller, attrs)?;
        if !constant_time_eq::constant_time_eq(&expected, hmac) {
            return Err(Error::AuthFailed);
        }
        self.nonce_tpm = nonce.to_vec();
        Ok(())
    }

    fn compute_hmac(
        &self,
        auth_value: &[u8],
        cp_hash: &[u8],
        nonce_newer: &[u8],
        nonce_older: &[u8],
        attrs: u8,
    ) -> Result<Vec<u8>> {
        let mut key = Zeroizing::new(self.key.to_vec());
        if self.policy_auth || !auth_value.is_empty() {
            key.extend_from_slice(auth_value);
        }
        let mut data = Vec::with_capacity(cp_hash.len() + nonce_newer.len() + nonce_older.len() + 1);
        data.extend_from_slice(cp_hash);
        data.extend_from_slice(nonce_newer);
        data.extend_from_slice(nonce_older);
        data.push(attrs);
        hmac(self.auth_hash, &key, &data)
    }

    pub(crate) fn encrypt_param(&self, auth_value: &[u8], data: &mut [u8], nonce_tpm: &[u8]) -> Result<()> {
        let (mut key, mut iv) = self.param_key(auth_value, &self.nonce_caller, nonce_tpm)?;
        aes_cfb_encrypt(&key, &iv, data);
        key.zeroize();
        iv.zeroize();
        Ok(())
    }

    pub(crate) fn decrypt_param(&self, auth_value: &[u8], data: &mut [u8], nonce_tpm: &[u8]) -> Result<()> {
        let (mut key, mut iv) = self.param_key(auth_value, nonce_tpm, &self.nonce_caller)?;
        aes_cfb_decrypt(&key, &iv, data);
        key.zeroize();
        iv.zeroize();
        Ok(())
    }

    fn param_key(&self, auth_value: &[u8], context_u: &[u8], context_v: &[u8]) -> Result<([u8; 16], [u8; 16])> {
        let mut session_value = Zeroizing::new(self.key.to_vec());
        session_value.extend_from_slice(auth_value);
        let derived = kdfa(
            self.auth_hash,
            &session_value,
            b"CFB",
            context_u,
            context_v,
            usize::from(self.symmetric.key_bits) + 128,
        )?;
        if derived.len() < 32 {
            return Err(Error::InsecureTransport);
        }
        let mut key = [0u8; 16];
        let mut iv = [0u8; 16];
        key.copy_from_slice(&derived[..16]);
        iv.copy_from_slice(&derived[16..32]);
        Ok((key, iv))
    }

    pub(crate) fn flush(mut self, tpm: &mut Tpm) -> Result<()> {
        crate::commands::flush_context(tpm, self.handle)?;
        self.key.zeroize();
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.key.zeroize();
    }
}

fn hash_bits(algorithm: u16) -> Result<usize> {
    Ok(crate::Hash::from_tpm_algorithm(algorithm)?.output_size() * 8)
}

pub(crate) fn random_bytes(len: usize) -> Result<Vec<u8>> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|_| Error::InsecureTransport)?;
    Ok(bytes)
}

pub(crate) fn make_salt(tpm: &mut Tpm, name_alg: u16) -> Result<(Zeroizing<Vec<u8>>, Vec<u8>)> {
    let salt_key = tpm.salt_key.as_ref().ok_or(Error::InsecureTransport)?;
    let (salt_x, salt_y) = match crate::PublicKey::from_protocol(&salt_key.public)? {
        crate::PublicKey::EccP256 {
            x,
            y,
        } => (x, y),
        _ => return Err(Error::Unsupported("salt key must be ECC P-256")),
    };
    let salt_public = crypto::p256::PublicKey::from_x_y(&salt_x, &salt_y).map_err(|_| Error::InsecureTransport)?;
    let ephemeral = crypto::p256::SecretKey::generate().map_err(|_| Error::InsecureTransport)?;
    let shared = ephemeral.ecdh(&salt_public).map_err(|_| Error::InsecureTransport)?;
    let ephemeral_public = ephemeral.public_key();
    let (ephemeral_x, ephemeral_y) = ephemeral_public.x_y();

    let hash_len = crate::Hash::from_tpm_algorithm(name_alg)?.output_size();
    let salt = kdfe(name_alg, &shared, b"SECRET", &ephemeral_x, &salt_x, hash_len * 8)?;

    let mut writer = Writer::new();
    writer.tpm2b(&ephemeral_x)?;
    writer.tpm2b(&ephemeral_y)?;
    Ok((salt, writer.into_vec()))
}

pub(crate) fn kdfa(
    algorithm: u16,
    key: &[u8],
    label: &[u8],
    context_u: &[u8],
    context_v: &[u8],
    bits: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    match algorithm {
        protocol::TPM_ALG_SHA1 => kdfa_generic::<crypto::sha1::Sha1>(key, label, context_u, context_v, bits),
        protocol::TPM_ALG_SHA256 => kdfa_generic::<crypto::sha2::Sha256>(key, label, context_u, context_v, bits),
        protocol::TPM_ALG_SHA384 => kdfa_generic::<crypto::sha2::Sha384>(key, label, context_u, context_v, bits),
        protocol::TPM_ALG_SHA512 => kdfa_generic::<crypto::sha2::Sha512>(key, label, context_u, context_v, bits),
        _ => Err(Error::Unsupported("KDF hash algorithm")),
    }
}

fn kdfa_generic<H: crypto::Hasher>(
    key: &[u8],
    label: &[u8],
    context_u: &[u8],
    context_v: &[u8],
    bits: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = bits.div_ceil(8);
    if bytes == 0 {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let mut output = Zeroizing::new(Vec::with_capacity(bytes));
    let mut counter = 1u32;
    while output.len() < bytes {
        let mut data = Vec::with_capacity(4 + label.len() + 1 + context_u.len() + context_v.len() + 4);
        data.extend_from_slice(&counter.to_be_bytes());
        data.extend_from_slice(label);
        data.push(0);
        data.extend_from_slice(context_u);
        data.extend_from_slice(context_v);
        data.extend_from_slice(&(bits as u32).to_be_bytes());
        let mac = crypto::hmac::Hmac::<H>::mac(key, &data);
        output.extend_from_slice(mac.as_ref());
        counter = counter
            .checked_add(1)
            .ok_or(Error::InvalidArgument("KDF counter overflow"))?;
    }
    output.truncate(bytes);
    Ok(output)
}

pub(crate) fn kdfe(
    algorithm: u16,
    z: &[u8],
    label: &[u8],
    party_u: &[u8],
    party_v: &[u8],
    bits: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    match algorithm {
        protocol::TPM_ALG_SHA1 => kdfe_generic::<crypto::sha1::Sha1>(z, label, party_u, party_v, bits),
        protocol::TPM_ALG_SHA256 => kdfe_generic::<crypto::sha2::Sha256>(z, label, party_u, party_v, bits),
        protocol::TPM_ALG_SHA384 => kdfe_generic::<crypto::sha2::Sha384>(z, label, party_u, party_v, bits),
        protocol::TPM_ALG_SHA512 => kdfe_generic::<crypto::sha2::Sha512>(z, label, party_u, party_v, bits),
        _ => Err(Error::Unsupported("KDFe hash algorithm")),
    }
}

fn kdfe_generic<H: crypto::Hasher>(
    z: &[u8],
    label: &[u8],
    party_u: &[u8],
    party_v: &[u8],
    bits: usize,
) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = bits.div_ceil(8);
    if bytes == 0 {
        return Ok(Zeroizing::new(Vec::new()));
    }
    let mut output = Zeroizing::new(Vec::with_capacity(bytes));
    let mut counter = 1u32;
    while output.len() < bytes {
        let mut data = Vec::with_capacity(4 + z.len() + label.len() + 1 + party_u.len() + party_v.len());
        data.extend_from_slice(&counter.to_be_bytes());
        data.extend_from_slice(z);
        data.extend_from_slice(label);
        data.push(0);
        data.extend_from_slice(party_u);
        data.extend_from_slice(party_v);
        let digest = H::hash(&data);
        output.extend_from_slice(digest.as_ref());
        counter = counter
            .checked_add(1)
            .ok_or(Error::InvalidArgument("KDFe counter overflow"))?;
    }
    output.truncate(bytes);
    Ok(output)
}

fn hmac(algorithm: u16, key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    match algorithm {
        protocol::TPM_ALG_SHA1 => Ok(crypto::hmac::Hmac::<crypto::sha1::Sha1>::mac(key, data)
            .as_ref()
            .to_vec()),
        protocol::TPM_ALG_SHA256 => Ok(crypto::hmac::Hmac::<crypto::sha2::Sha256>::mac(key, data)
            .as_ref()
            .to_vec()),
        protocol::TPM_ALG_SHA384 => Ok(crypto::hmac::Hmac::<crypto::sha2::Sha384>::mac(key, data)
            .as_ref()
            .to_vec()),
        protocol::TPM_ALG_SHA512 => Ok(crypto::hmac::Hmac::<crypto::sha2::Sha512>::mac(key, data)
            .as_ref()
            .to_vec()),
        _ => Err(Error::Unsupported("HMAC hash algorithm")),
    }
}

fn aes_cfb_encrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    let cipher = crypto::aes::Aes128Block::new(key);
    let mut feedback = *iv;
    for chunk in data.chunks_mut(16) {
        let keystream = cipher.encrypt_block(&feedback);
        for (byte, mask) in chunk.iter_mut().zip(keystream.iter()) {
            *byte ^= mask;
        }
        if chunk.len() == 16 {
            feedback.copy_from_slice(chunk);
        }
    }
}

fn aes_cfb_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    let cipher = crypto::aes::Aes128Block::new(key);
    let mut feedback = *iv;
    for chunk in data.chunks_mut(16) {
        let keystream = cipher.encrypt_block(&feedback);
        let next_feedback = if chunk.len() == 16 {
            let mut block = [0u8; 16];
            block.copy_from_slice(chunk);
            Some(block)
        } else {
            None
        };
        for (byte, mask) in chunk.iter_mut().zip(keystream.iter()) {
            *byte ^= mask;
        }
        if let Some(block) = next_feedback {
            feedback = block;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kdfa_known_vector() {
        let output = kdfa(protocol::TPM_ALG_SHA256, b"key", b"label", b"u", b"v", 256).unwrap();
        assert_eq!(
            output.as_slice(),
            &[
                0x09, 0xd3, 0xae, 0x1b, 0x4d, 0x20, 0x8d, 0x5f, 0xd2, 0xe1, 0x79, 0x41, 0x05, 0x91, 0x1c, 0xc3, 0x9c,
                0x99, 0x6c, 0xf8, 0xa8, 0x1a, 0x09, 0x72, 0xe0, 0x4b, 0x35, 0xb3, 0xce, 0xb2, 0xb3, 0x16,
            ]
        );
    }

    #[test]
    fn kdfe_known_vector() {
        let z: Vec<u8> = (0..32).collect();
        let u: Vec<u8> = (32..64).collect();
        let v: Vec<u8> = (64..96).collect();
        let output = kdfe(protocol::TPM_ALG_SHA256, &z, b"SECRET", &u, &v, 256).unwrap();
        assert_eq!(
            output.as_slice(),
            &[
                0x62, 0xcf, 0x85, 0xca, 0x35, 0x99, 0xcd, 0x91, 0x5a, 0x71, 0xa6, 0x33, 0x0c, 0x38, 0x85, 0xf9, 0x86,
                0x91, 0x8e, 0x12, 0x03, 0x7b, 0xa2, 0xe3, 0x95, 0x78, 0xf7, 0x26, 0x86, 0x41, 0x7c, 0xdb,
            ]
        );
    }

    #[test]
    fn aes_cfb_round_trip() {
        let key = [0x11u8; 16];
        let iv = [0x22u8; 16];
        let plaintext: Vec<u8> = (0..37).collect();
        let mut ciphertext = plaintext.clone();
        aes_cfb_encrypt(&key, &iv, &mut ciphertext);
        assert_ne!(ciphertext, plaintext);
        aes_cfb_decrypt(&key, &iv, &mut ciphertext);
        assert_eq!(ciphertext, plaintext);
    }
}
