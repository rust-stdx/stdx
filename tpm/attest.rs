//! Attestation and endorsement key certificates.

use crate::{
    Auth, EkAlgorithm, EkCertificate, Error, Hash, Key, Pcr, PcrValue, PublicKey, Quote, Result, Signature, Tpm,
    commands,
    protocol::{self, Reader, Writer},
    session::Session,
};

pub(crate) fn create_attestation_key(tpm: &mut Tpm) -> Result<Key> {
    let template = protocol::Public::storage_template();
    let (ek_handle, ek_public, ek_name) =
        commands::create_primary(tpm, protocol::TPM_RH_ENDORSEMENT, &template, &tpm.endorsement_auth.clone())?;
    let ek_qualified = commands::qualified_name(ek_public.name_alg, &ek_name, &[])?;
    let ek = Key {
        handle: ek_handle,
        public_area: ek_public.to_bytes()?,
        public: PublicKey::from_protocol(&ek_public)?,
        name: ek_name,
        qualified_name: ek_qualified,
        auth: Auth::empty(),
        persistent: false,
    };

    let ak_template =
        protocol::Public::ak_template(protocol::TPM_ECC_NIST_P256, protocol::TPM_ALG_SHA256, protocol::TPM_ALG_SHA256)?;
    let (private, public, _) = commands::create_with_password(tpm, &ek, &ak_template, &Auth::empty(), &[])?;
    let ak = commands::load(tpm, &ek, &private, &public, Auth::empty())?;
    let _ = tpm.flush_handle(ek.handle);
    Ok(ak)
}

pub(crate) fn quote(tpm: &mut Tpm, ak: &Key, pcrs: &[Pcr], nonce: &[u8]) -> Result<Quote> {
    if nonce.len() > 64 {
        return Err(Error::InvalidArgument("qualifying data is too long"));
    }
    let selection = selection_for(pcrs, tpm.pcr_count)?;
    let mut params = Writer::new();
    params.tpm2b(nonce)?;
    params.u16(protocol::TPM_ALG_ECDSA);
    params.u16(protocol::TPM_ALG_SHA256);
    params.bytes(&protocol::marshal_pcr_selection_list(&selection)?);

    let mut session = Session::start_hmac(tpm, 0, protocol::SymDefObject::NULL)?;
    let cp_hash = commands::cp_hash(protocol::TPM_CC_QUOTE, &[&ak.name], params.as_slice());
    let auth_command = session.auth_command(ak.auth.as_bytes(), &cp_hash, 0)?;
    let response = commands::execute_raw(
        tpm,
        protocol::TPM_CC_QUOTE,
        &[ak.handle],
        Some(&auth_command),
        params.as_slice(),
        0,
        1,
    )?;
    verify_session_response(&mut session, ak.auth.as_bytes(), &response, protocol::TPM_CC_QUOTE)?;
    let mut reader = Reader::new(&response.params);
    let attest = reader.tpm2b()?.to_vec();
    let signature_bytes = reader.bytes(reader.remaining())?.to_vec();
    reader.finish()?;
    session.flush(tpm)?;

    Ok(Quote {
        attest: protocol::Attest::parse(&attest)?,
        signature: Signature::from_protocol(&protocol::Signature::parse(&signature_bytes)?)?,
        signature_bytes,
        ak_public: ak.public.clone(),
        ak_qualified_name: ak.qualified_name.clone(),
    })
}

fn verify_session_response(
    session: &mut Session,
    auth_value: &[u8],
    response: &commands::Response,
    command: u32,
) -> Result<()> {
    if response.auth.len() != 1 {
        return Err(Error::Protocol("missing TPM response authorization"));
    }
    let auth = &response.auth[0];
    let rp_hash = commands::rp_hash(command, response.rc, &response.params);
    session.verify_response(auth_value, &rp_hash, &auth.nonce, auth.attrs, &auth.hmac)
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

pub(crate) fn verify_quote(quote: &Quote, selection: &[Pcr], nonce: &[u8], pcrs: &[PcrValue]) -> Result<()> {
    if quote.attest.attest_type != protocol::TPM_ST_ATTEST_QUOTE {
        return Err(Error::PolicyFailed);
    }
    if !constant_time_eq::constant_time_eq(&quote.attest.qualified_signer, &quote.ak_qualified_name) {
        return Err(Error::PolicyFailed);
    }
    if !constant_time_eq::constant_time_eq(&quote.attest.extra_data, nonce) {
        return Err(Error::PolicyFailed);
    }
    if !quote.attest.clock_info.safe {
        return Err(Error::PolicyFailed);
    }
    let (attested_selection, attested_digest) = match &quote.attest.attested {
        protocol::Attested::Quote {
            pcr_select,
            pcr_digest,
        } => (pcr_select, pcr_digest),
        _ => return Err(Error::PolicyFailed),
    };

    let expected = selection_for(selection, 32)?;
    if !same_selection(&expected, attested_selection) {
        return Err(Error::PolicyFailed);
    }
    let digest = crate::seal::pcr_digest(attested_selection, pcrs, 32)?;
    if !constant_time_eq::constant_time_eq(&digest, attested_digest) {
        return Err(Error::PolicyFailed);
    }

    let hash = match &quote.signature {
        Signature::Rsassa {
            hash, ..
        }
        | Signature::Rsapss {
            hash, ..
        }
        | Signature::Ecdsa {
            hash, ..
        } => *hash,
    };
    let digest = hash.hash(&quote.attest.raw);
    quote.signature.verify(&quote.ak_public, &digest)
}

fn same_selection(expected: &[protocol::PcrSelection], actual: &[protocol::PcrSelection]) -> bool {
    if expected.len() != actual.len() {
        return false;
    }
    for expected_bank in expected {
        let Some(actual_bank) = actual.iter().find(|bank| bank.hash == expected_bank.hash) else {
            return false;
        };
        if expected_bank.indices(32) != actual_bank.indices(32) {
            return false;
        }
    }
    true
}

pub(crate) fn read_ek_certificate(tpm: &mut Tpm, algorithm: EkAlgorithm) -> Result<Option<EkCertificate>> {
    let indices: &[u32] = match algorithm {
        EkAlgorithm::Rsa2048 => &[0x01C0_0002, 0x01C0_0012],
        EkAlgorithm::EccP256 => &[0x01C0_000A, 0x01C0_0014],
        EkAlgorithm::EccP384 => &[0x01C0_0016],
    };
    for &index in indices {
        let (public, name) = match commands::nv_read_public(tpm, index) {
            Ok(value) => value,
            Err(Error::Tpm {
                ..
            }) => continue,
            Err(error) => return Err(error),
        };
        let size = public.data_size;
        let mut last_error = None;
        for auth_handle in [protocol::TPM_RH_OWNER, index] {
            let auth = if auth_handle == protocol::TPM_RH_OWNER {
                tpm.owner_auth.clone()
            } else {
                Auth::empty()
            };
            let mut der = Vec::with_capacity(usize::from(size));
            let mut offset = 0u16;
            let mut ok = true;
            while offset < size {
                let chunk = (size - offset).min(tpm.nv_buffer_max.min(u16::MAX as usize) as u16);
                match commands::nv_read(tpm, auth_handle, index, &name, &auth, chunk, offset) {
                    Ok(data) if !data.is_empty() => {
                        der.extend_from_slice(&data);
                        offset = offset
                            .checked_add(data.len() as u16)
                            .ok_or(Error::Protocol("NV offset overflow"))?;
                    }
                    Ok(_) => {
                        last_error = Some(Error::Protocol("empty NV read"));
                        ok = false;
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error);
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return Ok(Some(EkCertificate {
                    index,
                    der,
                }));
            }
        }
        if let Some(error) = last_error {
            return Err(error);
        }
    }
    Ok(None)
}
