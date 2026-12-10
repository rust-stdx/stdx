//! TPM 2.0 wire structures used by this crate.
//!
//! This module intentionally implements only the subset needed by the public
//! API. Every parser is bounds checked, rejects trailing bytes, and never
//! panics on malformed input.

use std::fmt;

use crate::{Error, Result};

pub(crate) const TPM_ST_NO_SESSIONS: u16 = 0x8001;
pub(crate) const TPM_ST_SESSIONS: u16 = 0x8002;

pub(crate) const TPM_ALG_NULL: u16 = 0x0010;
pub(crate) const TPM_ALG_SHA1: u16 = 0x0004;
pub(crate) const TPM_ALG_SHA256: u16 = 0x000B;
pub(crate) const TPM_ALG_SHA384: u16 = 0x000C;
pub(crate) const TPM_ALG_SHA512: u16 = 0x000D;
pub(crate) const TPM_ALG_AES: u16 = 0x0006;
pub(crate) const TPM_ALG_CFB: u16 = 0x0043;
pub(crate) const TPM_ALG_RSA: u16 = 0x0001;
pub(crate) const TPM_ALG_ECC: u16 = 0x0023;
pub(crate) const TPM_ALG_KEYEDHASH: u16 = 0x0008;
pub(crate) const TPM_ALG_RSASSA: u16 = 0x0014;
pub(crate) const TPM_ALG_RSAPSS: u16 = 0x0016;
pub(crate) const TPM_ALG_ECDSA: u16 = 0x0018;
pub(crate) const TPM_ALG_ECDH: u16 = 0x0019;
pub(crate) const TPM_ALG_OAEP: u16 = 0x0017;

pub(crate) const TPM_ECC_NIST_P256: u16 = 0x0003;
pub(crate) const TPM_ECC_NIST_P384: u16 = 0x0004;
pub(crate) const TPM_ECC_NIST_P521: u16 = 0x0005;

pub(crate) const TPM_RH_OWNER: u32 = 0x4000_0001;
pub(crate) const TPM_RH_NULL: u32 = 0x4000_0007;
pub(crate) const TPM_RH_PW: u32 = 0x4000_0009;
pub(crate) const TPM_RH_ENDORSEMENT: u32 = 0x4000_000B;

pub(crate) const TPM_RS_PW: u32 = TPM_RH_PW;

pub(crate) const TPMA_OBJECT_FIXED_TPM: u32 = 1 << 1;
pub(crate) const TPMA_OBJECT_FIXED_PARENT: u32 = 1 << 4;
pub(crate) const TPMA_OBJECT_SENSITIVE_DATA_ORIGIN: u32 = 1 << 5;
pub(crate) const TPMA_OBJECT_USER_WITH_AUTH: u32 = 1 << 6;
pub(crate) const TPMA_OBJECT_ADMIN_WITH_POLICY: u32 = 1 << 7;
pub(crate) const TPMA_OBJECT_NO_DA: u32 = 1 << 10;
pub(crate) const TPMA_OBJECT_RESTRICTED: u32 = 1 << 16;
pub(crate) const TPMA_OBJECT_DECRYPT: u32 = 1 << 17;
pub(crate) const TPMA_OBJECT_SIGN: u32 = 1 << 18;

pub(crate) const TPMA_SESSION_CONTINUE: u8 = 1 << 0;
pub(crate) const TPMA_SESSION_DECRYPT: u8 = 1 << 5;
pub(crate) const TPMA_SESSION_ENCRYPT: u8 = 1 << 6;

pub(crate) const TPM_ST_ATTEST_QUOTE: u16 = 0x8018;
pub(crate) const TPM_ST_ATTEST_CERTIFY: u16 = 0x8017;
pub(crate) const TPM_ST_ATTEST_NV: u16 = 0x8014;

pub(crate) const TPM_GENERATED_VALUE: u32 = 0xFF54_4347;

pub(crate) const TPM_CC_GET_RANDOM: u32 = 0x0000_017B;
pub(crate) const TPM_CC_PCR_READ: u32 = 0x0000_017E;
pub(crate) const TPM_CC_PCR_EXTEND: u32 = 0x0000_0182;
pub(crate) const TPM_CC_GET_CAPABILITY: u32 = 0x0000_017A;
pub(crate) const TPM_CC_CREATE_PRIMARY: u32 = 0x0000_0131;
pub(crate) const TPM_CC_CREATE: u32 = 0x0000_0153;
pub(crate) const TPM_CC_LOAD: u32 = 0x0000_0157;
pub(crate) const TPM_CC_FLUSH_CONTEXT: u32 = 0x0000_0165;
pub(crate) const TPM_CC_EVICT_CONTROL: u32 = 0x0000_0120;
pub(crate) const TPM_CC_READ_PUBLIC: u32 = 0x0000_0173;
pub(crate) const TPM_CC_START_AUTH_SESSION: u32 = 0x0000_0176;
pub(crate) const TPM_CC_POLICY_PCR: u32 = 0x0000_017F;
pub(crate) const TPM_CC_POLICY_AUTH_VALUE: u32 = 0x0000_016B;
pub(crate) const TPM_CC_POLICY_COMMAND_CODE: u32 = 0x0000_016C;
pub(crate) const TPM_CC_POLICY_GET_DIGEST: u32 = 0x0000_0189;
pub(crate) const TPM_CC_UNSEAL: u32 = 0x0000_015E;
pub(crate) const TPM_CC_SIGN: u32 = 0x0000_015D;
pub(crate) const TPM_CC_RSA_DECRYPT: u32 = 0x0000_0159;
pub(crate) const TPM_CC_ECDH_ZGEN: u32 = 0x0000_0154;
pub(crate) const TPM_CC_QUOTE: u32 = 0x0000_0158;
pub(crate) const TPM_CC_NV_READ_PUBLIC: u32 = 0x0000_0169;
pub(crate) const TPM_CC_NV_READ: u32 = 0x0000_014E;
pub(crate) const TPM_CC_NV_INCREMENT: u32 = 0x0000_0134;

pub(crate) const TPM_CAP_TPM_PROPERTIES: u32 = 0x0000_0006;
pub(crate) const TPM_PT_PCR_COUNT: u32 = 0x0000_0112;
pub(crate) const TPM_PT_MAX_COMMAND_SIZE: u32 = 0x0000_011E;
pub(crate) const TPM_PT_MAX_RESPONSE_SIZE: u32 = 0x0000_011F;
pub(crate) const TPM_PT_NV_BUFFER_MAX: u32 = 0x0000_012C;
pub(crate) const TPM_PT_LOCKOUT_COUNTER: u32 = 0x0000_020E;
pub(crate) const TPM_PT_MAX_AUTH_FAIL: u32 = 0x0000_020F;
pub(crate) const TPM_PT_LOCKOUT_INTERVAL: u32 = 0x0000_0210;
pub(crate) const TPM_PT_LOCKOUT_RECOVERY: u32 = 0x0000_0211;

pub(crate) const TPM2_MAX_PCRS: usize = 32;
pub(crate) const TPM2_PCR_SELECT_MIN: usize = 3;

/// A big-endian TPM wire reader.
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
        }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        let bytes = self.bytes(1)?;
        Ok(bytes[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16> {
        let bytes = self.bytes(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        let bytes = self.bytes(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64> {
        let bytes = self.bytes(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).ok_or(Error::Protocol("length overflow"))?;
        if end > self.data.len() {
            return Err(Error::Protocol("truncated TPM structure"));
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    pub(crate) fn tpm2b(&mut self) -> Result<&'a [u8]> {
        let len = usize::from(self.u16()?);
        self.bytes(len)
    }

    pub(crate) fn finish(self) -> Result<()> {
        if self.pos == self.data.len() {
            Ok(())
        } else {
            Err(Error::Protocol("trailing bytes in TPM structure"))
        }
    }
}

/// A big-endian TPM wire writer.
#[derive(Default)]
pub(crate) struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::new(),
        }
    }

    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    pub(crate) fn into_vec(self) -> Vec<u8> {
        self.buf
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub(crate) fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    pub(crate) fn u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    pub(crate) fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_be_bytes());
    }

    pub(crate) fn bytes(&mut self, value: &[u8]) {
        self.buf.extend_from_slice(value);
    }

    pub(crate) fn tpm2b(&mut self, value: &[u8]) -> Result<()> {
        let len = u16::try_from(value.len()).map_err(|_| Error::InvalidArgument("TPM2B is too long"))?;
        self.u16(len);
        self.bytes(value);
        Ok(())
    }
}

/// A PCR bank selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PcrSelection {
    pub hash: u16,
    pub select: Vec<u8>,
}

impl PcrSelection {
    pub(crate) fn new(hash: u16, indices: &[u8], pcr_count: usize) -> Result<Self> {
        if !matches!(hash, TPM_ALG_SHA1 | TPM_ALG_SHA256 | TPM_ALG_SHA384 | TPM_ALG_SHA512) {
            return Err(Error::Unsupported("PCR hash algorithm"));
        }
        let bytes = pcr_count.div_ceil(8).max(TPM2_PCR_SELECT_MIN);
        if bytes > 4 {
            return Err(Error::Unsupported("more than 32 PCRs"));
        }
        let mut select = vec![0u8; bytes];
        for &index in indices {
            let index = usize::from(index);
            if index >= pcr_count {
                return Err(Error::InvalidArgument("PCR index out of range"));
            }
            select[index / 8] |= 1 << (index % 8);
        }
        Ok(Self {
            hash,
            select,
        })
    }

    pub(crate) fn marshal(&self, writer: &mut Writer) -> Result<()> {
        if self.select.len() < TPM2_PCR_SELECT_MIN || self.select.len() > 4 {
            return Err(Error::Protocol("invalid PCR selection size"));
        }
        writer.u16(self.hash);
        writer.u8(self.select.len() as u8);
        writer.bytes(&self.select);
        Ok(())
    }

    pub(crate) fn parse(reader: &mut Reader<'_>) -> Result<Self> {
        let hash = reader.u16()?;
        let size = usize::from(reader.u8()?);
        if !(TPM2_PCR_SELECT_MIN..=4).contains(&size) {
            return Err(Error::Protocol("invalid PCR selection size"));
        }
        let select = reader.bytes(size)?.to_vec();
        Ok(Self {
            hash,
            select,
        })
    }

    pub(crate) fn indices(&self, pcr_count: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for (byte_index, byte) in self.select.iter().enumerate() {
            for bit in 0..8 {
                if byte & (1 << bit) != 0 {
                    let index = byte_index * 8 + bit;
                    if index < pcr_count {
                        out.push(index as u8);
                    }
                }
            }
        }
        out
    }
}

pub(crate) fn marshal_pcr_selection_list(selections: &[PcrSelection]) -> Result<Vec<u8>> {
    let count = u32::try_from(selections.len()).map_err(|_| Error::InvalidArgument("too many PCR selections"))?;
    let mut writer = Writer::new();
    writer.u32(count);
    for selection in selections {
        selection.marshal(&mut writer)?;
    }
    Ok(writer.into_vec())
}

pub(crate) fn parse_pcr_selection_list(reader: &mut Reader<'_>) -> Result<Vec<PcrSelection>> {
    let count = reader.u32()? as usize;
    if count > 16 {
        return Err(Error::Protocol("too many PCR selections"));
    }
    let mut selections = Vec::with_capacity(count);
    for _ in 0..count {
        selections.push(PcrSelection::parse(reader)?);
    }
    Ok(selections)
}

/// A `TPMT_PUBLIC` public area.
#[derive(Clone, Debug)]
pub(crate) struct Public {
    pub object_type: u16,
    pub name_alg: u16,
    pub object_attributes: u32,
    pub auth_policy: Vec<u8>,
    pub parameters: PublicParameters,
    pub unique: PublicId,
}

#[derive(Clone, Debug)]
pub(crate) enum PublicParameters {
    Rsa {
        symmetric: SymDefObject,
        scheme: u16,
        scheme_hash: u16,
        key_bits: u16,
        exponent: u32,
    },
    Ecc {
        symmetric: SymDefObject,
        scheme: u16,
        scheme_hash: u16,
        curve: u16,
        kdf: u16,
        kdf_hash: u16,
    },
    KeyedHash {
        scheme: u16,
        scheme_hash: u16,
    },
    Other,
}

#[derive(Clone, Debug)]
pub(crate) enum PublicId {
    Rsa(Vec<u8>),
    Ecc { x: Vec<u8>, y: Vec<u8> },
    KeyedHash(Vec<u8>),
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SymDefObject {
    pub algorithm: u16,
    pub key_bits: u16,
    pub mode: u16,
}

impl SymDefObject {
    pub(crate) const NULL: Self = Self {
        algorithm: TPM_ALG_NULL,
        key_bits: 0,
        mode: 0,
    };

    pub(crate) const AES_128_CFB: Self = Self {
        algorithm: TPM_ALG_AES,
        key_bits: 128,
        mode: TPM_ALG_CFB,
    };
}

impl Public {
    pub(crate) fn storage_template() -> Self {
        Self {
            object_type: TPM_ALG_ECC,
            name_alg: TPM_ALG_SHA256,
            object_attributes: TPMA_OBJECT_FIXED_TPM
                | TPMA_OBJECT_FIXED_PARENT
                | TPMA_OBJECT_SENSITIVE_DATA_ORIGIN
                | TPMA_OBJECT_USER_WITH_AUTH
                | TPMA_OBJECT_RESTRICTED
                | TPMA_OBJECT_DECRYPT,
            auth_policy: Vec::new(),
            parameters: PublicParameters::Ecc {
                symmetric: SymDefObject::AES_128_CFB,
                scheme: TPM_ALG_NULL,
                scheme_hash: 0,
                curve: TPM_ECC_NIST_P256,
                kdf: TPM_ALG_NULL,
                kdf_hash: 0,
            },
            unique: PublicId::Ecc {
                x: Vec::new(),
                y: Vec::new(),
            },
        }
    }

    pub(crate) fn sealed_template(policy_digest: &[u8], da_protection: bool) -> Self {
        let mut attributes = TPMA_OBJECT_FIXED_TPM | TPMA_OBJECT_FIXED_PARENT | TPMA_OBJECT_ADMIN_WITH_POLICY;
        if !da_protection {
            attributes |= TPMA_OBJECT_NO_DA;
        }
        Self {
            object_type: TPM_ALG_KEYEDHASH,
            name_alg: TPM_ALG_SHA256,
            object_attributes: attributes,
            auth_policy: policy_digest.to_vec(),
            parameters: PublicParameters::KeyedHash {
                scheme: TPM_ALG_NULL,
                scheme_hash: 0,
            },
            unique: PublicId::KeyedHash(Vec::new()),
        }
    }

    pub(crate) fn ak_template(curve: u16, name_alg: u16, scheme_hash: u16) -> Result<Self> {
        let (scheme, parameters) = match curve {
            TPM_ECC_NIST_P256 | TPM_ECC_NIST_P384 => (
                TPM_ALG_ECDSA,
                PublicParameters::Ecc {
                    symmetric: SymDefObject::NULL,
                    scheme: TPM_ALG_ECDSA,
                    scheme_hash,
                    curve,
                    kdf: TPM_ALG_NULL,
                    kdf_hash: 0,
                },
            ),
            _ => return Err(Error::Unsupported("attestation key curve")),
        };
        Ok(Self {
            object_type: TPM_ALG_ECC,
            name_alg,
            object_attributes: TPMA_OBJECT_FIXED_TPM
                | TPMA_OBJECT_FIXED_PARENT
                | TPMA_OBJECT_SENSITIVE_DATA_ORIGIN
                | TPMA_OBJECT_USER_WITH_AUTH
                | TPMA_OBJECT_RESTRICTED
                | TPMA_OBJECT_SIGN,
            auth_policy: Vec::new(),
            parameters,
            unique: PublicId::Ecc {
                x: Vec::new(),
                y: Vec::new(),
            },
        })
        .inspect(|_public| {
            debug_assert_eq!(scheme, TPM_ALG_ECDSA);
        })
    }

    pub(crate) fn rsa_template(key_bits: u16, scheme_hash: u16) -> Result<Self> {
        if !matches!(key_bits, 2048 | 3072 | 4096) {
            return Err(Error::Unsupported("RSA key size"));
        }
        Ok(Self {
            object_type: TPM_ALG_RSA,
            name_alg: TPM_ALG_SHA256,
            object_attributes: TPMA_OBJECT_FIXED_TPM
                | TPMA_OBJECT_FIXED_PARENT
                | TPMA_OBJECT_SENSITIVE_DATA_ORIGIN
                | TPMA_OBJECT_USER_WITH_AUTH
                | TPMA_OBJECT_DECRYPT,
            auth_policy: Vec::new(),
            parameters: PublicParameters::Rsa {
                symmetric: SymDefObject::NULL,
                scheme: TPM_ALG_OAEP,
                scheme_hash,
                key_bits,
                exponent: 0,
            },
            unique: PublicId::Rsa(Vec::new()),
        })
    }

    pub(crate) fn ecdh_template(curve: u16, name_alg: u16, scheme_hash: u16) -> Result<Self> {
        match curve {
            TPM_ECC_NIST_P384 | TPM_ECC_NIST_P521 => {}
            _ => return Err(Error::Unsupported("ECDH curve")),
        }
        Ok(Self {
            object_type: TPM_ALG_ECC,
            name_alg,
            object_attributes: TPMA_OBJECT_FIXED_TPM
                | TPMA_OBJECT_FIXED_PARENT
                | TPMA_OBJECT_SENSITIVE_DATA_ORIGIN
                | TPMA_OBJECT_USER_WITH_AUTH
                | TPMA_OBJECT_DECRYPT,
            auth_policy: Vec::new(),
            parameters: PublicParameters::Ecc {
                symmetric: SymDefObject::NULL,
                scheme: TPM_ALG_ECDH,
                scheme_hash,
                curve,
                kdf: TPM_ALG_NULL,
                kdf_hash: 0,
            },
            unique: PublicId::Ecc {
                x: Vec::new(),
                y: Vec::new(),
            },
        })
    }

    pub(crate) fn signing_template(curve: u16, name_alg: u16, scheme_hash: u16) -> Result<Self> {
        let parameters = match curve {
            TPM_ECC_NIST_P256 | TPM_ECC_NIST_P384 | TPM_ECC_NIST_P521 => PublicParameters::Ecc {
                symmetric: SymDefObject::NULL,
                scheme: TPM_ALG_ECDSA,
                scheme_hash,
                curve,
                kdf: TPM_ALG_NULL,
                kdf_hash: 0,
            },
            _ => return Err(Error::Unsupported("signing key curve")),
        };
        Ok(Self {
            object_type: TPM_ALG_ECC,
            name_alg,
            object_attributes: TPMA_OBJECT_FIXED_TPM
                | TPMA_OBJECT_FIXED_PARENT
                | TPMA_OBJECT_SENSITIVE_DATA_ORIGIN
                | TPMA_OBJECT_USER_WITH_AUTH
                | TPMA_OBJECT_SIGN,
            auth_policy: Vec::new(),
            parameters,
            unique: PublicId::Ecc {
                x: Vec::new(),
                y: Vec::new(),
            },
        })
    }

    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut writer = Writer::with_capacity(128);
        writer.u16(self.object_type);
        writer.u16(self.name_alg);
        writer.u32(self.object_attributes);
        writer.tpm2b(&self.auth_policy)?;
        match &self.parameters {
            PublicParameters::Rsa {
                symmetric,
                scheme,
                scheme_hash,
                key_bits,
                exponent,
            } => {
                marshal_sym_def_object(*symmetric, &mut writer);
                writer.u16(*scheme);
                if *scheme != TPM_ALG_NULL {
                    writer.u16(*scheme_hash);
                }
                writer.u16(*key_bits);
                writer.u32(*exponent);
            }
            PublicParameters::Ecc {
                symmetric,
                scheme,
                scheme_hash,
                curve,
                kdf,
                kdf_hash,
            } => {
                marshal_sym_def_object(*symmetric, &mut writer);
                writer.u16(*scheme);
                if *scheme != TPM_ALG_NULL {
                    writer.u16(*scheme_hash);
                }
                writer.u16(*curve);
                writer.u16(*kdf);
                if *kdf != TPM_ALG_NULL {
                    writer.u16(*kdf_hash);
                }
            }
            PublicParameters::KeyedHash {
                scheme,
                scheme_hash,
            } => {
                writer.u16(*scheme);
                if *scheme != TPM_ALG_NULL {
                    writer.u16(*scheme_hash);
                }
            }
            PublicParameters::Other => {
                return Err(Error::Unsupported("public parameter type"));
            }
        }
        match &self.unique {
            PublicId::Rsa(bytes) => writer.tpm2b(bytes)?,
            PublicId::Ecc {
                x,
                y,
            } => {
                writer.tpm2b(x)?;
                writer.tpm2b(y)?;
            }
            PublicId::KeyedHash(bytes) => writer.tpm2b(bytes)?,
            PublicId::Other => return Err(Error::Unsupported("public unique type")),
        }
        Ok(writer.into_vec())
    }

    pub(crate) fn to_tpm2b(&self) -> Result<Vec<u8>> {
        let bytes = self.to_bytes()?;
        let mut writer = Writer::with_capacity(bytes.len() + 2);
        writer.tpm2b(&bytes)?;
        Ok(writer.into_vec())
    }

    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(bytes);
        let object_type = reader.u16()?;
        let name_alg = reader.u16()?;
        let object_attributes = reader.u32()?;
        let auth_policy = reader.tpm2b()?.to_vec();
        let parameters = match object_type {
            TPM_ALG_RSA => {
                let symmetric = parse_sym_def_object(&mut reader)?;
                let scheme = reader.u16()?;
                let scheme_hash = if scheme == TPM_ALG_NULL { 0 } else { reader.u16()? };
                PublicParameters::Rsa {
                    symmetric,
                    scheme,
                    scheme_hash,
                    key_bits: reader.u16()?,
                    exponent: reader.u32()?,
                }
            }
            TPM_ALG_ECC => {
                let symmetric = parse_sym_def_object(&mut reader)?;
                let scheme = reader.u16()?;
                let scheme_hash = if scheme == TPM_ALG_NULL { 0 } else { reader.u16()? };
                let curve = reader.u16()?;
                let kdf = reader.u16()?;
                let kdf_hash = if kdf == TPM_ALG_NULL { 0 } else { reader.u16()? };
                PublicParameters::Ecc {
                    symmetric,
                    scheme,
                    scheme_hash,
                    curve,
                    kdf,
                    kdf_hash,
                }
            }
            TPM_ALG_KEYEDHASH => {
                let scheme = reader.u16()?;
                let scheme_hash = if scheme == TPM_ALG_NULL { 0 } else { reader.u16()? };
                PublicParameters::KeyedHash {
                    scheme,
                    scheme_hash,
                }
            }
            _ => PublicParameters::Other,
        };
        let unique = match object_type {
            TPM_ALG_RSA => PublicId::Rsa(reader.tpm2b()?.to_vec()),
            TPM_ALG_ECC => PublicId::Ecc {
                x: reader.tpm2b()?.to_vec(),
                y: reader.tpm2b()?.to_vec(),
            },
            TPM_ALG_KEYEDHASH => PublicId::KeyedHash(reader.tpm2b()?.to_vec()),
            _ => PublicId::Other,
        };
        reader.finish()?;
        Ok(Self {
            object_type,
            name_alg,
            object_attributes,
            auth_policy,
            parameters,
            unique,
        })
    }
}

fn marshal_sym_def_object(value: SymDefObject, writer: &mut Writer) {
    writer.u16(value.algorithm);
    if value.algorithm != TPM_ALG_NULL {
        writer.u16(value.key_bits);
        writer.u16(value.mode);
    }
}

fn parse_sym_def_object(reader: &mut Reader<'_>) -> Result<SymDefObject> {
    let algorithm = reader.u16()?;
    if algorithm == TPM_ALG_NULL {
        return Ok(SymDefObject::NULL);
    }
    Ok(SymDefObject {
        algorithm,
        key_bits: reader.u16()?,
        mode: reader.u16()?,
    })
}

/// A `TPMT_SIGNATURE`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Signature {
    Rsassa { hash: u16, signature: Vec<u8> },
    Rsapss { hash: u16, signature: Vec<u8> },
    Ecdsa { hash: u16, r: Vec<u8>, s: Vec<u8> },
    Hmac { hash: u16, digest: Vec<u8> },
}

impl Signature {
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(bytes);
        let algorithm = reader.u16()?;
        let signature = match algorithm {
            TPM_ALG_RSASSA => Self::Rsassa {
                hash: reader.u16()?,
                signature: reader.tpm2b()?.to_vec(),
            },
            TPM_ALG_RSAPSS => Self::Rsapss {
                hash: reader.u16()?,
                signature: reader.tpm2b()?.to_vec(),
            },
            TPM_ALG_ECDSA => Self::Ecdsa {
                hash: reader.u16()?,
                r: reader.tpm2b()?.to_vec(),
                s: reader.tpm2b()?.to_vec(),
            },
            TPM_ALG_NULL => return Err(Error::Protocol("null signature")),
            _ => {
                let hash = reader.u16()?;
                let digest = reader.tpm2b()?.to_vec();
                Self::Hmac {
                    hash,
                    digest,
                }
            }
        };
        reader.finish()?;
        Ok(signature)
    }
}

/// `TPMS_CLOCK_INFO`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClockInfo {
    pub clock: u64,
    pub reset_count: u32,
    pub restart_count: u32,
    pub safe: bool,
}

/// A parsed `TPMS_ATTEST`.
#[derive(Clone, Debug)]
pub(crate) struct Attest {
    pub raw: Vec<u8>,
    pub attest_type: u16,
    pub qualified_signer: Vec<u8>,
    pub extra_data: Vec<u8>,
    pub clock_info: ClockInfo,
    pub firmware_version: u64,
    pub attested: Attested,
}

#[derive(Clone, Debug)]
pub(crate) enum Attested {
    Quote {
        pcr_select: Vec<PcrSelection>,
        pcr_digest: Vec<u8>,
    },
    Certify,
    NvCertify,
}

impl Attest {
    pub(crate) fn parse(raw: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(raw);
        let magic = reader.u32()?;
        if magic != TPM_GENERATED_VALUE {
            return Err(Error::Protocol("invalid attestation magic"));
        }
        let attest_type = reader.u16()?;
        let qualified_signer = reader.tpm2b()?.to_vec();
        let extra_data = reader.tpm2b()?.to_vec();
        let clock_info = ClockInfo {
            clock: reader.u64()?,
            reset_count: reader.u32()?,
            restart_count: reader.u32()?,
            safe: reader.u8()? != 0,
        };
        let firmware_version = reader.u64()?;
        let attested = match attest_type {
            TPM_ST_ATTEST_QUOTE => {
                let pcr_select = parse_pcr_selection_list(&mut reader)?;
                let pcr_digest = reader.tpm2b()?.to_vec();
                Attested::Quote {
                    pcr_select,
                    pcr_digest,
                }
            }
            TPM_ST_ATTEST_CERTIFY => {
                let _name = reader.tpm2b()?;
                let _qualified_name = reader.tpm2b()?;
                Attested::Certify
            }
            TPM_ST_ATTEST_NV => {
                let _index_name = reader.tpm2b()?;
                let _offset = reader.u16()?;
                let _nv_contents = reader.tpm2b()?;
                Attested::NvCertify
            }
            _ => return Err(Error::Unsupported("attestation type")),
        };
        reader.finish()?;
        Ok(Self {
            raw: raw.to_vec(),
            attest_type,
            qualified_signer,
            extra_data,
            clock_info,
            firmware_version,
            attested,
        })
    }
}

/// `TPMS_NV_PUBLIC`.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct NvPublic {
    pub index: u32,
    pub name_alg: u16,
    pub attributes: u32,
    pub auth_policy: Vec<u8>,
    pub data_size: u16,
}

impl NvPublic {
    pub(crate) fn parse_tpm2b(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(bytes);
        let public = reader.tpm2b()?;
        reader.finish()?;
        let mut reader = Reader::new(public);
        let index = reader.u32()?;
        let name_alg = reader.u16()?;
        let attributes = reader.u32()?;
        let auth_policy = reader.tpm2b()?.to_vec();
        let data_size = reader.u16()?;
        reader.finish()?;
        Ok(Self {
            index,
            name_alg,
            attributes,
            auth_policy,
            data_size,
        })
    }
}

/// A TPM return code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TpmRc(pub u32);

impl TpmRc {
    pub(crate) fn name(self) -> &'static str {
        match self.0 {
            0x000 => "TPM_RC_SUCCESS",
            0x100 => "TPM_RC_INITIALIZE",
            0x101 => "TPM_RC_FAILURE",
            0x103 => "TPM_RC_SEQUENCE",
            0x10B => "TPM_RC_PRIVATE",
            0x119 => "TPM_RC_HMAC",
            0x120 => "TPM_RC_DISABLED",
            0x121 => "TPM_RC_EXCLUSIVE",
            0x124 => "TPM_RC_AUTH_TYPE",
            0x125 => "TPM_RC_AUTH_MISSING",
            0x126 => "TPM_RC_POLICY",
            0x127 => "TPM_RC_PCR",
            0x128 => "TPM_RC_PCR_CHANGED",
            0x12D => "TPM_RC_UPGRADE",
            0x12E => "TPM_RC_TOO_MANY_CONTEXTS",
            0x12F => "TPM_RC_AUTH_UNAVAILABLE",
            0x130 => "TPM_RC_REBOOT",
            0x131 => "TPM_RC_UNBALANCED",
            0x142 => "TPM_RC_COMMAND_SIZE",
            0x143 => "TPM_RC_COMMAND_CODE",
            0x144 => "TPM_RC_AUTHSIZE",
            0x145 => "TPM_RC_AUTH_CONTEXT",
            0x146 => "TPM_RC_NV_RANGE",
            0x147 => "TPM_RC_NV_SIZE",
            0x148 => "TPM_RC_NV_LOCKED",
            0x149 => "TPM_RC_NV_AUTHORIZATION",
            0x14A => "TPM_RC_NV_UNINITIALIZED",
            0x14B => "TPM_RC_NV_SPACE",
            0x14C => "TPM_RC_NV_DEFINED",
            0x150 => "TPM_RC_BAD_CONTEXT",
            0x151 => "TPM_RC_CPHASH",
            0x152 => "TPM_RC_PARENT",
            0x153 => "TPM_RC_NEEDS_TEST",
            0x154 => "TPM_RC_NO_RESULT",
            0x155 => "TPM_RC_SENSITIVE",
            0x080 => "TPM_RC_VALUE",
            0x083 => "TPM_RC_HASH",
            0x095 => "TPM_RC_SIZE",
            0x098 => "TPM_RC_ATTRIBUTES",
            0x09C => "TPM_RC_KEY",
            0x08E => "TPM_RC_AUTH_FAIL",
            0x08D => "TPM_RC_SCHEME",
            0x08F => "TPM_RC_INTEGRITY",
            _ => "TPM_RC_UNKNOWN",
        }
    }

    pub(crate) fn is_lockout(self) -> bool {
        // TPM_RC_LOCKOUT is format-one with the parameter number; the low byte is 0x21.
        self.0 & 0x3F == 0x21
    }

    pub(crate) fn is_auth_fail(self) -> bool {
        self.0 & 0x80 != 0 && matches!(self.0 & 0x3F, 0x0E | 0x22)
    }

    pub(crate) fn is_policy_fail(self) -> bool {
        self.0 & 0x80 != 0 && self.0 & 0x3F == 0x1D
    }

    pub(crate) fn is_retry(self) -> bool {
        self.0 & 0x80 == 0 && matches!(self.0 & 0x3F, 0x08 | 0x0A | 0x22)
    }
}

impl fmt::Debug for TpmRc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}(0x{:08x})", self.name(), self.0)
    }
}

impl fmt::Display for TpmRc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (0x{:08x})", self.name(), self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_rejects_truncation_and_trailing_bytes() {
        let mut reader = Reader::new(&[0x00, 0x01, 0x00, 0x00, 0x00, 0x02]);
        assert_eq!(reader.u16().unwrap(), 1);
        assert_eq!(reader.u32().unwrap(), 2);
        reader.finish().unwrap();

        let mut reader = Reader::new(&[0x00]);
        assert!(reader.u16().is_err());

        let mut reader = Reader::new(&[0x00, 0x00, 0x00]);
        reader.u16().unwrap();
        assert!(reader.finish().is_err());
    }

    #[test]
    fn pcr_selection_round_trip() {
        let selection = PcrSelection::new(TPM_ALG_SHA256, &[0, 7, 23], 24).unwrap();
        let mut writer = Writer::new();
        selection.marshal(&mut writer).unwrap();
        let mut reader = Reader::new(writer.as_slice());
        assert_eq!(PcrSelection::parse(&mut reader).unwrap(), selection);
        reader.finish().unwrap();
    }

    #[test]
    fn pcr_selection_rejects_out_of_range() {
        assert!(PcrSelection::new(TPM_ALG_SHA256, &[24], 24).is_err());
    }

    #[test]
    fn storage_template_round_trip() {
        let template = Public::storage_template();
        let bytes = template.to_bytes().unwrap();
        let parsed = Public::parse(&bytes).unwrap();
        assert_eq!(parsed.object_type, TPM_ALG_ECC);
        assert_eq!(parsed.name_alg, TPM_ALG_SHA256);
        assert_eq!(parsed.to_bytes().unwrap(), bytes);
    }

    #[test]
    fn malformed_public_is_rejected() {
        assert!(Public::parse(&[0x00, 0x23]).is_err());
        let mut bytes = Public::storage_template().to_bytes().unwrap();
        bytes.push(0);
        assert!(Public::parse(&bytes).is_err());
    }

    #[test]
    fn return_codes_are_decoded() {
        assert_eq!(TpmRc(0x100).name(), "TPM_RC_INITIALIZE");
        assert!(TpmRc(0x922).is_retry());
        assert!(TpmRc(0x98E).is_auth_fail());
        assert!(TpmRc(0x9A2).is_auth_fail());
        assert!(TpmRc(0x99D).is_policy_fail());
        assert!(TpmRc(0x921).is_lockout());
        assert!(!TpmRc(0x9A2).is_retry());
    }
}
