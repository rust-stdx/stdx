//! Sealing and unsealing.

use zeroize::Zeroizing;

use crate::{
    Auth, Error, Hash, Pcr, PcrValue, Result, SealOptions, SealedBlob, Tpm, commands,
    protocol::{self, Reader, Writer},
    session::Session,
};

const MAGIC: &[u8; 8] = b"STDXTPM\0";
const VERSION: u8 = 1;

pub(crate) fn seal(tpm: &mut Tpm, data: &[u8], options: SealOptions) -> Result<SealedBlob> {
    if data.len() > 128 {
        return Err(Error::InvalidArgument("sealed data is too large (the TPM limit is 128 bytes)"));
    }
    if options.pcrs.is_empty() && options.auth.as_bytes().is_empty() {
        return Err(Error::InvalidArgument(
            "a seal policy needs at least one PCR or an authorization value",
        ));
    }
    commands::ensure_parent(tpm)?;
    let parent = tpm.parent.clone().ok_or(Error::InsecureTransport)?;
    let selection = selection_for(&options.pcrs, tpm.pcr_count)?;
    let values = tpm.pcr_read(&options.pcrs)?;
    let pcr_digest = pcr_digest(&selection, &values, tpm.pcr_count)?;

    let trial = Session::start_trial(tpm, 0, protocol::SymDefObject::NULL)?;
    if !selection.is_empty() {
        commands::policy_pcr(tpm, trial.handle, &pcr_digest, &selection)?;
    }
    if !options.auth.as_bytes().is_empty() {
        commands::policy_auth_value(tpm, trial.handle)?;
    }
    commands::policy_command_code(tpm, trial.handle, protocol::TPM_CC_UNSEAL)?;
    let policy_digest = commands::policy_get_digest(tpm, trial.handle)?;
    trial.flush(tpm)?;

    let public = protocol::Public::sealed_template(&policy_digest, options.da_protection);
    let mut session = Session::start_hmac(
        tpm,
        protocol::TPMA_SESSION_DECRYPT | protocol::TPMA_SESSION_CONTINUE,
        protocol::SymDefObject::AES_128_CFB,
    )?;
    let (private, out_public, _) = commands::create(tpm, &parent, &public, &options.auth, data, &mut session, &[])?;
    session.flush(tpm)?;

    Ok(SealedBlob {
        pcrs: options.pcrs,
        pcr_digest,
        policy_digest,
        public: out_public,
        private,
        has_auth: !options.auth.as_bytes().is_empty(),
        da_protection: options.da_protection,
    })
}

pub(crate) fn unseal(tpm: &mut Tpm, blob: &SealedBlob, auth: Auth) -> Result<Zeroizing<Vec<u8>>> {
    commands::ensure_parent(tpm)?;
    let parent = tpm.parent.clone().ok_or(Error::InsecureTransport)?;
    let selection = selection_for(&blob.pcrs, tpm.pcr_count)?;
    let object = commands::load(tpm, &parent, &blob.private, &blob.public, auth.clone())?;
    let result = commands::unseal(tpm, &object, &selection, &blob.pcr_digest, &auth, blob.has_auth);
    let _ = tpm.flush_handle(object.handle);
    result
}

fn selection_for(pcrs: &[Pcr], pcr_count: usize) -> Result<Vec<protocol::PcrSelection>> {
    let mut banks: Vec<Hash> = Vec::new();
    for pcr in pcrs {
        if !banks.contains(&pcr.bank) {
            banks.push(pcr.bank);
        }
    }
    let mut selection = Vec::with_capacity(banks.len());
    for bank in banks {
        let indices: Vec<u8> = pcrs
            .iter()
            .filter(|pcr| pcr.bank == bank)
            .map(|pcr| pcr.index)
            .collect();
        selection.push(protocol::PcrSelection::new(bank.tpm_algorithm(), &indices, pcr_count)?);
    }
    Ok(selection)
}

pub(crate) fn pcr_digest(
    selection: &[protocol::PcrSelection],
    values: &[PcrValue],
    pcr_count: usize,
) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    for bank in selection {
        for index in bank.indices(pcr_count) {
            let pcr = Pcr {
                bank: Hash::from_tpm_algorithm(bank.hash)?,
                index,
            };
            let value = values
                .iter()
                .find(|value| value.pcr == pcr)
                .ok_or(Error::Protocol("missing PCR value for policy"))?;
            data.extend_from_slice(&value.digest);
        }
    }
    Ok(Hash::Sha256.hash(&data))
}

pub(crate) fn encode(blob: &SealedBlob) -> Result<Vec<u8>> {
    let mut writer = Writer::new();
    writer.bytes(MAGIC);
    writer.u8(VERSION);
    let mut flags = 0u8;
    if blob.has_auth {
        flags |= 1;
    }
    if blob.da_protection {
        flags |= 2;
    }
    writer.u8(flags);
    writer.u16(0);
    writer.u16(blob.pcrs.len() as u16);
    for pcr in &blob.pcrs {
        writer.u16(pcr.bank.tpm_algorithm());
        writer.u8(pcr.index);
    }
    writer.tpm2b(&blob.pcr_digest)?;
    writer.tpm2b(&blob.policy_digest)?;
    writer.tpm2b(&blob.public)?;
    writer.tpm2b(&blob.private)?;
    Ok(writer.into_vec())
}

pub(crate) fn decode(bytes: &[u8]) -> Result<SealedBlob> {
    if bytes.len() > 64 * 1024 {
        return Err(Error::Protocol("sealed blob is too large"));
    }
    let mut reader = Reader::new(bytes);
    if reader.bytes(8)? != MAGIC {
        return Err(Error::Protocol("invalid sealed blob magic"));
    }
    if reader.u8()? != VERSION {
        return Err(Error::Protocol("unsupported sealed blob version"));
    }
    let flags = reader.u8()?;
    if flags & !0b11 != 0 {
        return Err(Error::Protocol("unknown sealed blob flags"));
    }
    let _reserved = reader.u16()?;
    let count = reader.u16()? as usize;
    if count > 64 {
        return Err(Error::Protocol("too many PCRs in sealed blob"));
    }
    let mut pcrs = Vec::with_capacity(count);
    for _ in 0..count {
        let bank = Hash::from_tpm_algorithm(reader.u16()?)?;
        let index = reader.u8()?;
        pcrs.push(Pcr {
            bank,
            index,
        });
    }
    let pcr_digest = reader.tpm2b()?.to_vec();
    let policy_digest = reader.tpm2b()?.to_vec();
    let public = reader.tpm2b()?.to_vec();
    let private = reader.tpm2b()?.to_vec();
    reader.finish()?;
    Ok(SealedBlob {
        pcrs,
        pcr_digest,
        policy_digest,
        public,
        private,
        has_auth: flags & 1 != 0,
        da_protection: flags & 2 != 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blob() -> SealedBlob {
        SealedBlob {
            pcrs: vec![Pcr::sha256(0), Pcr::sha256(7)],
            pcr_digest: vec![0x11; 32],
            policy_digest: vec![0x22; 32],
            public: vec![0x33; 46],
            private: vec![0x44; 126],
            has_auth: true,
            da_protection: false,
        }
    }

    #[test]
    fn sealed_blob_round_trip() {
        let blob = blob();
        let bytes = encode(&blob).unwrap();
        let decoded = decode(&bytes).unwrap();
        assert_eq!(decoded.pcrs, blob.pcrs);
        assert_eq!(decoded.pcr_digest, blob.pcr_digest);
        assert_eq!(decoded.policy_digest, blob.policy_digest);
        assert_eq!(decoded.public, blob.public);
        assert_eq!(decoded.private, blob.private);
        assert!(decoded.has_auth);
        assert!(!decoded.da_protection);
    }

    #[test]
    fn sealed_blob_rejects_truncation_and_corruption() {
        let bytes = encode(&blob()).unwrap();
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        let mut corrupted = bytes.clone();
        corrupted[0] ^= 0xff;
        assert!(decode(&corrupted).is_err());
        let mut trailing = bytes;
        trailing.push(0);
        assert!(decode(&trailing).is_err());
    }
}
