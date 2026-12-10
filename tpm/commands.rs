//! Typed TPM commands and the low-level command/response exchange.

use std::time::Duration;

use zeroize::Zeroizing;

use crate::{
    Auth, Error, Hash, Key, KeyBlob, KeyParent, KeyTemplate, Pcr, PcrValue, PersistentHandle, PublicKey, Result,
    Signature, Tpm,
    protocol::{self, Reader, Writer},
    session::{AuthCommand, Session},
    tpm_error,
};

pub(crate) struct Response {
    pub(crate) handles: Vec<u32>,
    pub(crate) params: Vec<u8>,
    pub(crate) auth: Vec<AuthResponse>,
    pub(crate) rc: u32,
}

pub(crate) struct AuthResponse {
    pub(crate) nonce: Vec<u8>,
    pub(crate) attrs: u8,
    pub(crate) hmac: Vec<u8>,
}

pub(crate) fn execute_raw(
    tpm: &mut Tpm,
    command: u32,
    handles: &[u32],
    auth: Option<&AuthCommand>,
    params: &[u8],
    response_handles: usize,
    response_sessions: usize,
) -> Result<Response> {
    let mut body = Vec::with_capacity(4 * handles.len() + params.len() + 64);
    for handle in handles {
        body.extend_from_slice(&handle.to_be_bytes());
    }
    if let Some(auth) = auth {
        let mut auth_writer = Writer::new();
        auth_writer.u32(auth.handle);
        auth_writer.tpm2b(&auth.nonce)?;
        auth_writer.u8(auth.attrs);
        auth_writer.tpm2b(&auth.hmac)?;
        let auth_bytes = auth_writer.into_vec();
        body.extend_from_slice(&(auth_bytes.len() as u32).to_be_bytes());
        body.extend_from_slice(&auth_bytes);
    }
    body.extend_from_slice(params);

    let tag = if auth.is_some() {
        protocol::TPM_ST_SESSIONS
    } else {
        protocol::TPM_ST_NO_SESSIONS
    };
    let size = 10usize
        .checked_add(body.len())
        .ok_or(Error::InvalidArgument("command is too large"))?;
    if size > tpm.max_command_size {
        return Err(Error::InvalidArgument("command is larger than TPM2_PT_MAX_COMMAND_SIZE"));
    }
    let mut command_bytes = Vec::with_capacity(size);
    command_bytes.extend_from_slice(&tag.to_be_bytes());
    command_bytes.extend_from_slice(&(size as u32).to_be_bytes());
    command_bytes.extend_from_slice(&command.to_be_bytes());
    command_bytes.extend_from_slice(&body);

    let mut response_bytes = Vec::new();
    let mut attempts = 0;
    loop {
        tpm.transport.transact(
            &command_bytes,
            tpm.max_response_size.min(crate::MAX_RESPONSE_SIZE),
            tpm.timeout,
            &mut response_bytes,
        )?;

        let mut reader = Reader::new(&response_bytes);
        let response_tag = reader.u16()?;
        let response_size = reader.u32()? as usize;
        if response_size != response_bytes.len() {
            return Err(Error::Protocol("TPM response size mismatch"));
        }
        let rc = reader.u32()?;
        if rc != 0 {
            let rc = protocol::TpmRc(rc);
            if rc.is_retry() && attempts < 3 {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            return Err(tpm_error(command, rc));
        }
        if response_tag != tag {
            return Err(Error::Protocol("unexpected TPM response tag"));
        }

        let mut handles = Vec::with_capacity(response_handles);
        for _ in 0..response_handles {
            handles.push(reader.u32()?);
        }

        let params;
        let mut auth = Vec::with_capacity(response_sessions);
        if response_tag == protocol::TPM_ST_SESSIONS {
            let param_size = reader.u32()? as usize;
            params = reader.bytes(param_size)?.to_vec();
            for _ in 0..response_sessions {
                let nonce = reader.tpm2b()?.to_vec();
                let attrs = reader.u8()?;
                let hmac = reader.tpm2b()?.to_vec();
                auth.push(AuthResponse {
                    nonce,
                    attrs,
                    hmac,
                });
            }
        } else {
            params = reader.bytes(reader.remaining())?.to_vec();
        }
        reader.finish()?;
        return Ok(Response {
            handles,
            params,
            auth,
            rc,
        });
    }
}

pub(crate) fn cp_hash(command: u32, names: &[&[u8]], params: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(8 + names.iter().map(|name| name.len()).sum::<usize>() + params.len());
    data.extend_from_slice(&command.to_be_bytes());
    for name in names {
        data.extend_from_slice(name);
    }
    data.extend_from_slice(params);
    Hash::Sha256.hash(&data)
}

pub(crate) fn rp_hash(command: u32, rc: u32, params: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(8 + params.len());
    data.extend_from_slice(&rc.to_be_bytes());
    data.extend_from_slice(&command.to_be_bytes());
    data.extend_from_slice(params);
    Hash::Sha256.hash(&data)
}

fn verify_session_response(session: &mut Session, auth_value: &[u8], response: &Response, command: u32) -> Result<()> {
    if response.auth.len() != 1 {
        return Err(Error::Protocol("missing TPM response authorization"));
    }
    let auth = &response.auth[0];
    let rp_hash = rp_hash(command, response.rc, &response.params);
    session.verify_response(auth_value, &rp_hash, &auth.nonce, auth.attrs, &auth.hmac)
}

fn password_auth(auth: &Auth) -> AuthCommand {
    AuthCommand {
        handle: protocol::TPM_RS_PW,
        nonce: Vec::new(),
        attrs: 0,
        hmac: auth.as_bytes().to_vec(),
    }
}

/// Starts an HMAC session that protects a non-empty authorization value.
///
/// Empty values use an unsalted session because they carry no secret. Non-empty
/// values use a salted session so an observer cannot brute-force the value
/// offline from the authorization HMAC.
fn auth_session(tpm: &mut Tpm, auth: &Auth) -> Result<Session> {
    if auth.is_empty() {
        Session::start_unsalted_hmac(tpm, 0, protocol::SymDefObject::NULL)
    } else {
        Session::start_hmac(tpm, 0, protocol::SymDefObject::NULL)
    }
}

pub(crate) fn get_capability_properties(tpm: &mut Tpm) -> Result<Vec<(u32, u32)>> {
    get_capability_properties_range(tpm, 0x0000_0100, 0x0000_007f)
}

pub(crate) fn get_capability_properties_range(tpm: &mut Tpm, start: u32, count: u32) -> Result<Vec<(u32, u32)>> {
    let mut writer = Writer::new();
    writer.u32(protocol::TPM_CAP_TPM_PROPERTIES);
    writer.u32(start);
    writer.u32(count);
    let response = execute_raw(tpm, protocol::TPM_CC_GET_CAPABILITY, &[], None, writer.as_slice(), 0, 0)?;
    let mut reader = Reader::new(&response.params);
    let _more = reader.u8()?;
    let capability = reader.u32()?;
    if capability != protocol::TPM_CAP_TPM_PROPERTIES {
        return Err(Error::Protocol("unexpected capability type"));
    }
    let count = reader.u32()? as usize;
    if count > 1024 {
        return Err(Error::Protocol("too many TPM properties"));
    }
    let mut properties = Vec::with_capacity(count);
    for _ in 0..count {
        properties.push((reader.u32()?, reader.u32()?));
    }
    reader.finish()?;
    Ok(properties)
}

fn persistent_handles(tpm: &mut Tpm) -> Result<Vec<u32>> {
    let mut handles = Vec::new();
    let mut start = 0x8100_0000u32;
    loop {
        let mut writer = Writer::new();
        writer.u32(0x0000_0001); // TPM_CAP_HANDLES
        writer.u32(start);
        writer.u32(0x0000_0040);
        let response = execute_raw(tpm, protocol::TPM_CC_GET_CAPABILITY, &[], None, writer.as_slice(), 0, 0)?;
        let mut reader = Reader::new(&response.params);
        let more = reader.u8()?;
        let capability = reader.u32()?;
        if capability != 0x0000_0001 {
            return Err(Error::Protocol("unexpected capability type"));
        }
        let count = reader.u32()? as usize;
        if count > 0x40 {
            return Err(Error::Protocol("too many persistent handles"));
        }
        for _ in 0..count {
            handles.push(reader.u32()?);
        }
        reader.finish()?;
        if handles.len() > 4096 {
            return Err(Error::Protocol("too many persistent handles"));
        }
        if more == 0 || count < 0x40 {
            break;
        }
        let last = *handles.last().ok_or(Error::Protocol("missing persistent handle"))?;
        if last == 0x81FF_FFFF {
            break;
        }
        start = last + 1;
    }
    Ok(handles)
}

pub(crate) fn read_public(tpm: &mut Tpm, handle: u32) -> Result<(protocol::Public, Vec<u8>, Vec<u8>)> {
    let response = execute_raw(tpm, protocol::TPM_CC_READ_PUBLIC, &[handle], None, &[], 0, 0)?;
    let mut reader = Reader::new(&response.params);
    let public = reader.tpm2b()?.to_vec();
    let name = reader.tpm2b()?.to_vec();
    let qualified_name = reader.tpm2b()?.to_vec();
    reader.finish()?;
    Ok((protocol::Public::parse(&public)?, name, qualified_name))
}

pub(crate) fn flush_context(tpm: &mut Tpm, handle: u32) -> Result<()> {
    let mut params = Writer::new();
    params.u32(handle);
    match execute_raw(tpm, protocol::TPM_CC_FLUSH_CONTEXT, &[], None, params.as_slice(), 0, 0) {
        Ok(_) => Ok(()),
        // The TPM flushes sessions automatically when continueSession is not
        // set, so a best-effort flush can legitimately find nothing.
        Err(Error::Tpm {
            rc, ..
        }) if rc & 0x3F == 0x0B || (0x18..=0x1E).contains(&(rc & 0x3F)) => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn start_auth_session(
    tpm: &mut Tpm,
    salt_handle: u32,
    bind: u32,
    nonce_caller: &[u8],
    encrypted_salt: &[u8],
    session_type: u8,
    symmetric: protocol::SymDefObject,
    auth_hash: u16,
) -> Result<(u32, Vec<u8>)> {
    let mut params = Writer::new();
    params.tpm2b(nonce_caller)?;
    params.tpm2b(encrypted_salt)?;
    params.u8(session_type);
    params.u16(symmetric.algorithm);
    if symmetric.algorithm != protocol::TPM_ALG_NULL {
        params.u16(symmetric.key_bits);
        params.u16(symmetric.mode);
    }
    params.u16(auth_hash);
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_START_AUTH_SESSION,
        &[salt_handle, bind],
        None,
        params.as_slice(),
        1,
        0,
    )?;
    let handle = *response
        .handles
        .first()
        .ok_or(Error::Protocol("missing session handle"))?;
    let mut reader = Reader::new(&response.params);
    let nonce_tpm = reader.tpm2b()?.to_vec();
    reader.finish()?;
    tpm.track_handle(handle);
    Ok((handle, nonce_tpm))
}

pub(crate) fn ensure_salt_key(tpm: &mut Tpm) -> Result<()> {
    if tpm.salt_key.is_some() {
        return Ok(());
    }
    let public = protocol::Public::storage_template();
    let (handle, public, _name) =
        create_primary(tpm, protocol::TPM_RH_ENDORSEMENT, &public, &tpm.endorsement_auth.clone())?;
    tpm.salt_key = Some(crate::SaltKey {
        handle,
        public,
    });
    Ok(())
}

pub(crate) fn ensure_parent(tpm: &mut Tpm) -> Result<()> {
    if tpm.parent.is_some() {
        return Ok(());
    }
    ensure_salt_key(tpm)?;
    let template = protocol::Public::storage_template();
    let (handle, _public, _name) = create_primary(tpm, protocol::TPM_RH_OWNER, &template, &tpm.owner_auth.clone())?;
    let (public, name, qualified_name) = read_public(tpm, handle)?;
    let key = Key {
        handle,
        public_area: public.to_bytes()?,
        public: PublicKey::from_protocol(&public)?,
        name,
        qualified_name,
        auth: Auth::empty(),
        persistent: false,
    };
    tpm.parent = Some(key);
    Ok(())
}

pub(crate) fn create_primary(
    tpm: &mut Tpm,
    hierarchy: u32,
    template: &protocol::Public,
    auth: &Auth,
) -> Result<(u32, protocol::Public, Vec<u8>)> {
    let sensitive = sensitive_create(&Auth::empty(), &[])?;
    let public = template.to_tpm2b()?;
    let mut params = Writer::new();
    params.bytes(&sensitive);
    params.bytes(&public);
    params.tpm2b(&[])?;
    params.u32(0);

    // The very first salt-key primary has no key to salt a session with, so it
    // must use an unsalted session. All later primaries use a salted session
    // when the hierarchy has a secret to protect.
    let mut session = if auth.is_empty() || tpm.salt_key.is_none() {
        Session::start_unsalted_hmac(tpm, 0, protocol::SymDefObject::NULL)?
    } else {
        Session::start_hmac(tpm, 0, protocol::SymDefObject::NULL)?
    };
    let hierarchy_bytes = hierarchy.to_be_bytes();
    let cp_hash = cp_hash(protocol::TPM_CC_CREATE_PRIMARY, &[&hierarchy_bytes], params.as_slice());
    let auth_command = session.auth_command(auth.as_bytes(), &cp_hash, 0)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_CREATE_PRIMARY,
        &[hierarchy],
        Some(&auth_command),
        params.as_slice(),
        1,
        1,
    )?;
    verify_session_response(&mut session, auth.as_bytes(), &response, protocol::TPM_CC_CREATE_PRIMARY)?;
    session.flush(tpm)?;
    let handle = *response
        .handles
        .first()
        .ok_or(Error::Protocol("missing primary handle"))?;
    let mut reader = Reader::new(&response.params);
    let out_public = reader.tpm2b()?.to_vec();
    let _creation_data = reader.tpm2b()?;
    let _creation_hash = reader.tpm2b()?;
    read_ticket(&mut reader)?;
    let name = reader.tpm2b()?.to_vec();
    reader.finish()?;
    tpm.track_handle(handle);
    Ok((handle, protocol::Public::parse(&out_public)?, name))
}

pub(crate) fn create(
    tpm: &mut Tpm,
    parent: &Key,
    public: &protocol::Public,
    auth_value: &Auth,
    data: &[u8],
    session: &mut Session,
    parent_auth: &[u8],
) -> Result<(Vec<u8>, Vec<u8>, protocol::Public)> {
    let mut sensitive = sensitive_create(auth_value, data)?;
    if sensitive.len() < 2 {
        return Err(Error::Protocol("invalid sensitive structure"));
    }
    session.encrypt_param(parent_auth, &mut sensitive[2..], &session.nonce_tpm)?;
    let public = public.to_tpm2b()?;
    let mut params = Vec::with_capacity(sensitive.len() + public.len() + 8);
    params.extend_from_slice(&sensitive);
    params.extend_from_slice(&public);
    params.extend_from_slice(&[0, 0]); // outsideInfo: empty TPM2B_DATA
    params.extend_from_slice(&0u32.to_be_bytes()); // creationPCR: empty

    let cp_hash = cp_hash(protocol::TPM_CC_CREATE, &[&parent.name], &params);
    let auth_command = session.auth_command(parent_auth, &cp_hash, session.attrs)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_CREATE,
        &[parent.handle],
        Some(&auth_command),
        &params,
        0,
        1,
    )?;
    verify_session_response(session, parent_auth, &response, protocol::TPM_CC_CREATE)?;

    let mut reader = Reader::new(&response.params);
    let private = reader.tpm2b()?.to_vec();
    let out_public = reader.tpm2b()?.to_vec();
    let _creation_data = reader.tpm2b()?;
    let _creation_hash = reader.tpm2b()?;
    read_ticket(&mut reader)?;
    reader.finish()?;
    Ok((private, out_public.clone(), protocol::Public::parse(&out_public)?))
}

pub(crate) fn load(tpm: &mut Tpm, parent: &Key, private: &[u8], public: &[u8], auth: Auth) -> Result<Key> {
    let mut params = Writer::new();
    params.tpm2b(private)?;
    params.tpm2b(public)?;
    let mut session = auth_session(tpm, &parent.auth)?;
    let cp_hash = cp_hash(protocol::TPM_CC_LOAD, &[&parent.name], params.as_slice());
    let auth_command = session.auth_command(parent.auth.as_bytes(), &cp_hash, 0)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_LOAD,
        &[parent.handle],
        Some(&auth_command),
        params.as_slice(),
        1,
        1,
    )?;
    verify_session_response(&mut session, parent.auth.as_bytes(), &response, protocol::TPM_CC_LOAD)?;
    session.flush(tpm)?;
    let handle = *response
        .handles
        .first()
        .ok_or(Error::Protocol("missing loaded handle"))?;
    let mut reader = Reader::new(&response.params);
    let _name = reader.tpm2b()?;
    reader.finish()?;
    tpm.track_handle(handle);
    let (public_area, name, qualified_name) = read_public(tpm, handle)?;
    Ok(Key {
        handle,
        public_area: public_area.to_bytes()?,
        public: PublicKey::from_protocol(&public_area)?,
        name,
        qualified_name,
        auth,
        persistent: false,
    })
}

pub(crate) fn persist(tpm: &mut Tpm, key: &Key, handle: PersistentHandle) -> Result<()> {
    if persistent_handles(tpm)?.contains(&handle.get()) {
        return Err(Error::PersistentHandleInUse);
    }
    match evict_control(tpm, key.handle, &key.name, handle.get()) {
        // TPM_RC_NV_DEFINED means the persistent handle is already occupied.
        Err(Error::Tpm {
            rc: 0x14C, ..
        }) => Err(Error::PersistentHandleInUse),
        result => result,
    }
}

pub(crate) fn evict(tpm: &mut Tpm, handle: PersistentHandle) -> Result<()> {
    if !persistent_handles(tpm)?.contains(&handle.get()) {
        return Err(Error::InvalidArgument("persistent handle is not defined"));
    }
    let (_, name, _) = read_public(tpm, handle.get())?;
    evict_control(tpm, handle.get(), &name, handle.get())
}

pub(crate) fn load_persistent(tpm: &mut Tpm, handle: PersistentHandle, auth: Auth) -> Result<Key> {
    let (public_area, name, qualified_name) = read_public(tpm, handle.get())?;
    Ok(Key {
        handle: handle.get(),
        public_area: public_area.to_bytes()?,
        public: PublicKey::from_protocol(&public_area)?,
        name,
        qualified_name,
        auth,
        persistent: true,
    })
}

fn evict_control(tpm: &mut Tpm, object_handle: u32, object_name: &[u8], persistent_handle: u32) -> Result<()> {
    let mut params = Writer::new();
    params.u32(persistent_handle);
    let owner_auth = tpm.owner_auth.clone();
    let mut session = auth_session(tpm, &owner_auth)?;
    let owner_bytes = protocol::TPM_RH_OWNER.to_be_bytes();
    let cp_hash = cp_hash(protocol::TPM_CC_EVICT_CONTROL, &[&owner_bytes, object_name], params.as_slice());
    let auth_command = session.auth_command(owner_auth.as_bytes(), &cp_hash, 0)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_EVICT_CONTROL,
        &[protocol::TPM_RH_OWNER, object_handle],
        Some(&auth_command),
        params.as_slice(),
        0,
        1,
    )?;
    verify_session_response(&mut session, owner_auth.as_bytes(), &response, protocol::TPM_CC_EVICT_CONTROL)?;
    session.flush(tpm)?;
    Ok(())
}

fn read_ticket(reader: &mut Reader<'_>) -> Result<()> {
    let _tag = reader.u16()?;
    let _hierarchy = reader.u32()?;
    let _digest = reader.tpm2b()?;
    Ok(())
}

fn sensitive_create(auth: &Auth, data: &[u8]) -> Result<Vec<u8>> {
    let mut inner = Writer::new();
    inner.tpm2b(auth.as_bytes())?;
    inner.tpm2b(data)?;
    let inner = inner.into_vec();
    let mut outer = Writer::with_capacity(inner.len() + 2);
    outer.tpm2b(&inner)?;
    Ok(outer.into_vec())
}

pub(crate) fn qualified_name(name_alg: u16, name: &[u8], parent_qualified_name: &[u8]) -> Result<Vec<u8>> {
    let mut data = Vec::with_capacity(name.len() + parent_qualified_name.len());
    data.extend_from_slice(name);
    data.extend_from_slice(parent_qualified_name);
    let digest = crate::hash(name_alg, &data)?;
    let mut qualified = Vec::with_capacity(2 + digest.len());
    qualified.extend_from_slice(&name_alg.to_be_bytes());
    qualified.extend_from_slice(&digest);
    Ok(qualified)
}

pub(crate) fn fill_random(tpm: &mut Tpm, output: &mut [u8]) -> Result<()> {
    let mut offset = 0;
    while offset < output.len() {
        let remaining = output.len() - offset;
        let request = remaining.min(u16::MAX as usize) as u16;
        let mut params = Writer::new();
        params.u16(request);
        let response = execute_raw(tpm, protocol::TPM_CC_GET_RANDOM, &[], None, params.as_slice(), 0, 0)?;
        let mut reader = Reader::new(&response.params);
        let bytes = reader.tpm2b()?;
        reader.finish()?;
        if bytes.is_empty() {
            return Err(Error::Protocol("TPM returned no random bytes"));
        }
        let take = bytes.len().min(remaining);
        output[offset..offset + take].copy_from_slice(&bytes[..take]);
        offset += take;
    }
    Ok(())
}

pub(crate) fn pcr_read(tpm: &mut Tpm, pcrs: &[Pcr]) -> Result<Vec<PcrValue>> {
    let selection = build_selection(pcrs, tpm.pcr_count)?;
    let params = protocol::marshal_pcr_selection_list(&selection)?;
    let response = execute_raw(tpm, protocol::TPM_CC_PCR_READ, &[], None, &params, 0, 0)?;
    let mut reader = Reader::new(&response.params);
    let _update_counter = reader.u32()?;
    let returned_selection = protocol::parse_pcr_selection_list(&mut reader)?;
    let count = reader.u32()? as usize;
    if count > protocol::TPM2_MAX_PCRS * 16 {
        return Err(Error::Protocol("too many PCR digests"));
    }
    let mut digests = Vec::with_capacity(count);
    for _ in 0..count {
        digests.push(reader.tpm2b()?.to_vec());
    }
    reader.finish()?;

    let mut read = Vec::new();
    let mut digest_index = 0;
    for bank in &returned_selection {
        let bank_hash = Hash::from_tpm_algorithm(bank.hash)?;
        for index in bank.indices(tpm.pcr_count) {
            let digest = digests
                .get(digest_index)
                .ok_or(Error::Protocol("missing PCR digest"))?
                .clone();
            digest_index += 1;
            if digest.len() != bank_hash.output_size() {
                return Err(Error::Protocol("PCR digest length mismatch"));
            }
            read.push(PcrValue {
                pcr: Pcr {
                    bank: bank_hash,
                    index,
                },
                digest,
            });
        }
    }
    if digest_index != digests.len() {
        return Err(Error::Protocol("unexpected extra PCR digests"));
    }
    let mut values = Vec::with_capacity(pcrs.len());
    for pcr in pcrs {
        let value = read
            .iter()
            .find(|value| value.pcr == *pcr)
            .ok_or(Error::Unsupported("one or more requested PCR banks are not allocated"))?;
        values.push(value.clone());
    }
    Ok(values)
}

pub(crate) fn pcr_extend(tpm: &mut Tpm, pcr: Pcr, digest: &[u8]) -> Result<()> {
    if usize::from(pcr.index) >= tpm.pcr_count {
        return Err(Error::InvalidArgument("PCR index out of range"));
    }
    if digest.len() != pcr.bank.output_size() {
        return Err(Error::InvalidArgument("digest length does not match PCR bank"));
    }
    let mut params = Writer::new();
    params.u32(1);
    params.u16(pcr.bank.tpm_algorithm());
    params.bytes(digest);
    let auth = password_auth(&Auth::empty());
    execute_raw(
        tpm,
        protocol::TPM_CC_PCR_EXTEND,
        &[u32::from(pcr.index)],
        Some(&auth),
        params.as_slice(),
        0,
        1,
    )?;
    Ok(())
}

fn build_selection(pcrs: &[Pcr], pcr_count: usize) -> Result<Vec<protocol::PcrSelection>> {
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

fn key_template(template: KeyTemplate) -> Result<protocol::Public> {
    match template {
        KeyTemplate::EcdsaP256 => protocol::Public::signing_template(
            protocol::TPM_ECC_NIST_P256,
            protocol::TPM_ALG_SHA256,
            protocol::TPM_ALG_SHA256,
        ),
        KeyTemplate::EcdsaP384 => protocol::Public::signing_template(
            protocol::TPM_ECC_NIST_P384,
            protocol::TPM_ALG_SHA384,
            protocol::TPM_ALG_SHA384,
        ),
        KeyTemplate::EcdsaP521 => protocol::Public::signing_template(
            protocol::TPM_ECC_NIST_P521,
            protocol::TPM_ALG_SHA512,
            protocol::TPM_ALG_SHA512,
        ),
        KeyTemplate::EcdhP384 => protocol::Public::ecdh_template(
            protocol::TPM_ECC_NIST_P384,
            protocol::TPM_ALG_SHA384,
            protocol::TPM_ALG_SHA384,
        ),
        KeyTemplate::EcdhP521 => protocol::Public::ecdh_template(
            protocol::TPM_ECC_NIST_P521,
            protocol::TPM_ALG_SHA512,
            protocol::TPM_ALG_SHA512,
        ),
        KeyTemplate::Rsa2048 => protocol::Public::rsa_template(2048, protocol::TPM_ALG_SHA256),
        KeyTemplate::Rsa3072 => protocol::Public::rsa_template(3072, protocol::TPM_ALG_SHA256),
    }
}

pub(crate) fn create_key_with_auth(tpm: &mut Tpm, template: KeyTemplate, auth: Auth) -> Result<Key> {
    ensure_parent(tpm)?;
    let parent = tpm.parent.clone().ok_or(Error::InsecureTransport)?;
    let public = key_template(template)?;
    let (private, out_public, _) = create_with_password(tpm, &parent, &public, &auth, &[])?;
    load(tpm, &parent, &private, &out_public, auth)
}

pub(crate) fn create_key_blob(tpm: &mut Tpm, template: KeyTemplate, auth: Auth) -> Result<KeyBlob> {
    ensure_parent(tpm)?;
    let parent = tpm.parent.clone().ok_or(Error::InsecureTransport)?;
    let public = key_template(template)?;
    let (private, out_public, _) = create_with_password(tpm, &parent, &public, &auth, &[])?;
    Ok(KeyBlob {
        parent: KeyParent::Owner,
        public: out_public,
        private,
    })
}

pub(crate) fn load_key_blob(tpm: &mut Tpm, blob: &KeyBlob, auth: Auth) -> Result<Key> {
    if blob.parent != KeyParent::Owner {
        return Err(Error::Unsupported("key blob parent"));
    }
    ensure_parent(tpm)?;
    let parent = tpm.parent.clone().ok_or(Error::InsecureTransport)?;
    load(tpm, &parent, &blob.private, &blob.public, auth)
}

pub(crate) fn create_with_password(
    tpm: &mut Tpm,
    parent: &Key,
    public: &protocol::Public,
    auth: &Auth,
    data: &[u8],
) -> Result<(Vec<u8>, Vec<u8>, protocol::Public)> {
    let mut sensitive = sensitive_create(auth, data)?;
    if sensitive.len() < 2 {
        return Err(Error::Protocol("invalid sensitive structure"));
    }
    let attrs = protocol::TPMA_SESSION_DECRYPT | protocol::TPMA_SESSION_CONTINUE;
    let mut session = Session::start_hmac(tpm, attrs, protocol::SymDefObject::AES_128_CFB)?;
    session.encrypt_param(parent.auth.as_bytes(), &mut sensitive[2..], &session.nonce_tpm)?;
    let public = public.to_tpm2b()?;
    let mut params = Vec::with_capacity(sensitive.len() + public.len() + 8);
    params.extend_from_slice(&sensitive);
    params.extend_from_slice(&public);
    params.extend_from_slice(&[0, 0]);
    params.extend_from_slice(&0u32.to_be_bytes());
    let cp_hash = cp_hash(protocol::TPM_CC_CREATE, &[&parent.name], &params);
    let auth_command = session.auth_command(parent.auth.as_bytes(), &cp_hash, attrs)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_CREATE,
        &[parent.handle],
        Some(&auth_command),
        &params,
        0,
        1,
    )?;
    verify_session_response(&mut session, parent.auth.as_bytes(), &response, protocol::TPM_CC_CREATE)?;
    session.flush(tpm)?;
    let mut reader = Reader::new(&response.params);
    let private = reader.tpm2b()?.to_vec();
    let out_public = reader.tpm2b()?.to_vec();
    let _creation_data = reader.tpm2b()?;
    let _creation_hash = reader.tpm2b()?;
    read_ticket(&mut reader)?;
    reader.finish()?;
    Ok((private, out_public.clone(), protocol::Public::parse(&out_public)?))
}

pub(crate) fn sign(tpm: &mut Tpm, key: &Key, hash: Hash, digest: &[u8]) -> Result<Signature> {
    if digest.len() != hash.output_size() {
        return Err(Error::InvalidArgument("digest length does not match hash"));
    }
    let mut session = Session::start_hmac(tpm, 0, protocol::SymDefObject::NULL)?;
    let mut params = Writer::new();
    params.tpm2b(digest)?;
    params.u16(protocol::TPM_ALG_ECDSA);
    params.u16(hash.tpm_algorithm());
    params.u16(0x8024); // TPM_ST_HASHCHECK
    params.u32(protocol::TPM_RH_NULL);
    params.tpm2b(&[])?;
    let cp_hash = cp_hash(protocol::TPM_CC_SIGN, &[&key.name], params.as_slice());
    let auth_command = session.auth_command(key.auth.as_bytes(), &cp_hash, 0)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_SIGN,
        &[key.handle],
        Some(&auth_command),
        params.as_slice(),
        0,
        1,
    )?;
    verify_session_response(&mut session, key.auth.as_bytes(), &response, protocol::TPM_CC_SIGN)?;
    let signature = protocol::Signature::parse(&response.params)?;
    session.flush(tpm)?;
    Signature::from_protocol(&signature)
}

pub(crate) fn rsa_decrypt(tpm: &mut Tpm, key: &Key, ciphertext: &[u8], label: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let modulus_len = match &key.public {
        PublicKey::Rsa {
            n, ..
        } => n.len(),
        _ => return Err(Error::InvalidArgument("key is not an RSA key")),
    };
    if ciphertext.len() != modulus_len {
        return Err(Error::InvalidArgument("ciphertext length does not match the RSA modulus"));
    }

    let mut session = Session::start_hmac(
        tpm,
        protocol::TPMA_SESSION_ENCRYPT | protocol::TPMA_SESSION_CONTINUE,
        protocol::SymDefObject::AES_128_CFB,
    )?;
    let mut params = Writer::new();
    params.tpm2b(ciphertext)?;
    params.u16(protocol::TPM_ALG_OAEP);
    params.u16(protocol::TPM_ALG_SHA256);
    params.tpm2b(label)?;

    let cp_hash = cp_hash(protocol::TPM_CC_RSA_DECRYPT, &[&key.name], params.as_slice());
    let attrs = protocol::TPMA_SESSION_ENCRYPT | protocol::TPMA_SESSION_CONTINUE;
    let auth_command = session.auth_command(key.auth.as_bytes(), &cp_hash, attrs)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_RSA_DECRYPT,
        &[key.handle],
        Some(&auth_command),
        params.as_slice(),
        0,
        1,
    )?;
    verify_session_response(&mut session, key.auth.as_bytes(), &response, protocol::TPM_CC_RSA_DECRYPT)?;

    let mut reader = Reader::new(&response.params);
    let mut message = reader.tpm2b()?.to_vec();
    reader.finish()?;
    let nonce = response
        .auth
        .first()
        .ok_or(Error::Protocol("missing response nonce"))?
        .nonce
        .clone();
    session.decrypt_param(key.auth.as_bytes(), &mut message, &nonce)?;
    session.flush(tpm)?;
    Ok(Zeroizing::new(message))
}

pub(crate) fn ecdh_zgen(tpm: &mut Tpm, key: &Key, peer: &PublicKey) -> Result<Zeroizing<Vec<u8>>> {
    let (x, y, expected_len) = match (&key.public, peer) {
        (
            PublicKey::EccP384 {
                ..
            },
            PublicKey::EccP384 {
                x,
                y,
            },
        ) => (x.as_slice(), y.as_slice(), 48),
        (
            PublicKey::EccP521 {
                ..
            },
            PublicKey::EccP521 {
                x,
                y,
            },
        ) => (x.as_slice(), y.as_slice(), 66),
        _ => return Err(Error::InvalidArgument("ECDH key and peer must use the same curve")),
    };
    if x.len() != expected_len || y.len() != expected_len {
        return Err(Error::InvalidArgument("invalid ECDH peer point"));
    }

    let mut point = Writer::new();
    point.tpm2b(x)?;
    point.tpm2b(y)?;
    let point = point.into_vec();
    let mut params = Writer::new();
    params.tpm2b(&point)?;

    let mut session = Session::start_hmac(
        tpm,
        protocol::TPMA_SESSION_ENCRYPT | protocol::TPMA_SESSION_CONTINUE,
        protocol::SymDefObject::AES_128_CFB,
    )?;
    let cp_hash = cp_hash(protocol::TPM_CC_ECDH_ZGEN, &[&key.name], params.as_slice());
    let attrs = protocol::TPMA_SESSION_ENCRYPT | protocol::TPMA_SESSION_CONTINUE;
    let auth_command = session.auth_command(key.auth.as_bytes(), &cp_hash, attrs)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_ECDH_ZGEN,
        &[key.handle],
        Some(&auth_command),
        params.as_slice(),
        0,
        1,
    )?;
    verify_session_response(&mut session, key.auth.as_bytes(), &response, protocol::TPM_CC_ECDH_ZGEN)?;

    let mut reader = Reader::new(&response.params);
    let mut shared_point = reader.tpm2b()?.to_vec();
    reader.finish()?;
    let nonce = response
        .auth
        .first()
        .ok_or(Error::Protocol("missing response nonce"))?
        .nonce
        .clone();
    session.decrypt_param(key.auth.as_bytes(), &mut shared_point, &nonce)?;
    session.flush(tpm)?;

    let mut reader = Reader::new(&shared_point);
    let z = reader.tpm2b()?.to_vec();
    let _y = reader.tpm2b()?;
    reader.finish()?;
    if z.len() != expected_len {
        return Err(Error::Protocol("invalid ECDH shared point"));
    }
    Ok(Zeroizing::new(z))
}

pub(crate) fn policy_pcr(
    tpm: &mut Tpm,
    session_handle: u32,
    digest: &[u8],
    selection: &[protocol::PcrSelection],
) -> Result<()> {
    let mut params = Writer::new();
    params.tpm2b(digest)?;
    params.bytes(&protocol::marshal_pcr_selection_list(selection)?);
    execute_raw(
        tpm,
        protocol::TPM_CC_POLICY_PCR,
        &[session_handle],
        None,
        params.as_slice(),
        0,
        0,
    )?;
    Ok(())
}

pub(crate) fn policy_auth_value(tpm: &mut Tpm, session_handle: u32) -> Result<()> {
    execute_raw(tpm, protocol::TPM_CC_POLICY_AUTH_VALUE, &[session_handle], None, &[], 0, 0)?;
    Ok(())
}

pub(crate) fn policy_command_code(tpm: &mut Tpm, session_handle: u32, code: u32) -> Result<()> {
    let mut params = Writer::new();
    params.u32(code);
    execute_raw(
        tpm,
        protocol::TPM_CC_POLICY_COMMAND_CODE,
        &[session_handle],
        None,
        params.as_slice(),
        0,
        0,
    )?;
    Ok(())
}

pub(crate) fn policy_get_digest(tpm: &mut Tpm, session_handle: u32) -> Result<Vec<u8>> {
    let response = execute_raw(tpm, protocol::TPM_CC_POLICY_GET_DIGEST, &[session_handle], None, &[], 0, 0)?;
    let mut reader = Reader::new(&response.params);
    let digest = reader.tpm2b()?.to_vec();
    reader.finish()?;
    Ok(digest)
}

pub(crate) fn unseal(
    tpm: &mut Tpm,
    object: &Key,
    selection: &[protocol::PcrSelection],
    pcr_digest: &[u8],
    auth_value: &Auth,
    policy_auth: bool,
) -> Result<Zeroizing<Vec<u8>>> {
    let mut session = Session::start_policy(
        tpm,
        protocol::TPMA_SESSION_ENCRYPT | protocol::TPMA_SESSION_CONTINUE,
        protocol::SymDefObject::AES_128_CFB,
    )?;
    session.policy_auth = policy_auth;
    if !selection.is_empty() {
        policy_pcr(tpm, session.handle, pcr_digest, selection).map_err(policy_error)?;
    }
    if policy_auth {
        policy_auth_value(tpm, session.handle).map_err(policy_error)?;
    }
    policy_command_code(tpm, session.handle, protocol::TPM_CC_UNSEAL).map_err(policy_error)?;
    let cp_hash = cp_hash(protocol::TPM_CC_UNSEAL, &[&object.name], &[]);
    let attrs = protocol::TPMA_SESSION_ENCRYPT | protocol::TPMA_SESSION_CONTINUE;
    let auth_command = session.auth_command(auth_value.as_bytes(), &cp_hash, attrs)?;
    let response = execute_raw(tpm, protocol::TPM_CC_UNSEAL, &[object.handle], Some(&auth_command), &[], 0, 1)?;
    verify_session_response(&mut session, auth_value.as_bytes(), &response, protocol::TPM_CC_UNSEAL)?;

    let mut reader = Reader::new(&response.params);
    let mut data = reader.tpm2b()?.to_vec();
    reader.finish()?;
    let nonce = response
        .auth
        .first()
        .ok_or(Error::Protocol("missing response nonce"))?
        .nonce
        .clone();
    session.decrypt_param(auth_value.as_bytes(), &mut data, &nonce)?;
    session.flush(tpm)?;
    Ok(Zeroizing::new(data))
}

fn policy_error(error: Error) -> Error {
    match error {
        Error::Tpm {
            ..
        } => Error::PolicyFailed,
        other => other,
    }
}

pub(crate) fn nv_read_public(tpm: &mut Tpm, index: u32) -> Result<(protocol::NvPublic, Vec<u8>)> {
    let response = execute_raw(tpm, protocol::TPM_CC_NV_READ_PUBLIC, &[index], None, &[], 0, 0)?;
    let mut reader = Reader::new(&response.params);
    let public_bytes = reader.tpm2b()?.to_vec();
    let name = reader.tpm2b()?.to_vec();
    reader.finish()?;
    let public = protocol::NvPublic::parse_tpm2b(&{
        let mut writer = Writer::new();
        writer.tpm2b(&public_bytes)?;
        writer.into_vec()
    })?;
    Ok((public, name))
}

pub(crate) fn nv_read(
    tpm: &mut Tpm,
    auth_handle: u32,
    index: u32,
    name: &[u8],
    auth: &Auth,
    size: u16,
    offset: u16,
) -> Result<Vec<u8>> {
    let mut params = Writer::new();
    params.u16(size);
    params.u16(offset);
    let handle_bytes = auth_handle.to_be_bytes();
    let names: &[&[u8]] = if auth_handle == index {
        &[name, name]
    } else {
        &[&handle_bytes, name]
    };
    let cp_hash = cp_hash(protocol::TPM_CC_NV_READ, names, params.as_slice());
    let mut session = auth_session(tpm, auth)?;
    let auth_command = session.auth_command(auth.as_bytes(), &cp_hash, 0)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_NV_READ,
        &[auth_handle, index],
        Some(&auth_command),
        params.as_slice(),
        0,
        1,
    )?;
    verify_session_response(&mut session, auth.as_bytes(), &response, protocol::TPM_CC_NV_READ)?;
    session.flush(tpm)?;
    let mut reader = Reader::new(&response.params);
    let data = reader.tpm2b()?.to_vec();
    reader.finish()?;
    Ok(data)
}

pub(crate) fn lockout_status(tpm: &mut Tpm) -> Result<crate::LockoutStatus> {
    let properties = get_capability_properties_range(tpm, protocol::TPM_PT_LOCKOUT_COUNTER, 4)?;
    let mut counter = None;
    let mut max_auth_fail = None;
    let mut interval = None;
    let mut recovery = None;
    for (property, value) in properties {
        match property {
            protocol::TPM_PT_LOCKOUT_COUNTER => counter = Some(value),
            protocol::TPM_PT_MAX_AUTH_FAIL => max_auth_fail = Some(value),
            protocol::TPM_PT_LOCKOUT_INTERVAL => interval = Some(value),
            protocol::TPM_PT_LOCKOUT_RECOVERY => recovery = Some(value),
            _ => {}
        }
    }
    Ok(crate::LockoutStatus {
        counter: counter.ok_or(Error::Unsupported("TPM lockout counter"))?,
        max_auth_fail: max_auth_fail.ok_or(Error::Unsupported("TPM max auth fail"))?,
        interval: interval.ok_or(Error::Unsupported("TPM lockout interval"))?,
        recovery: recovery.ok_or(Error::Unsupported("TPM lockout recovery"))?,
    })
}

fn validate_counter(public: &protocol::NvPublic) -> Result<()> {
    let kind = (public.attributes >> 4) & 0xF;
    if kind != 1 {
        return Err(Error::InvalidArgument("NV index is not a counter"));
    }
    if public.data_size != 8 {
        return Err(Error::InvalidArgument("NV counter is not 8 bytes"));
    }
    Ok(())
}

pub(crate) fn nv_counter_read(tpm: &mut Tpm, index: crate::CounterIndex) -> Result<u64> {
    let (public, name) = nv_read_public(tpm, index.get())?;
    validate_counter(&public)?;
    let auth = tpm.owner_auth.clone();
    let data = match nv_read(tpm, protocol::TPM_RH_OWNER, index.get(), &name, &auth, 8, 0) {
        Ok(data) => data,
        // A newly defined counter has no value until its first increment.
        Err(Error::Tpm {
            rc: 0x14A, ..
        }) => return Ok(0),
        Err(error) => return Err(error),
    };
    if data.len() != 8 {
        return Err(Error::Protocol("NV counter has the wrong size"));
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&data);
    Ok(u64::from_be_bytes(bytes))
}

pub(crate) fn nv_counter_increment(tpm: &mut Tpm, index: crate::CounterIndex) -> Result<()> {
    let (public, name) = nv_read_public(tpm, index.get())?;
    validate_counter(&public)?;
    let owner_bytes = protocol::TPM_RH_OWNER.to_be_bytes();
    let cp_hash = cp_hash(protocol::TPM_CC_NV_INCREMENT, &[&owner_bytes, &name], &[]);
    let owner_auth = tpm.owner_auth.clone();
    let mut session = auth_session(tpm, &owner_auth)?;
    let auth_command = session.auth_command(owner_auth.as_bytes(), &cp_hash, 0)?;
    let response = execute_raw(
        tpm,
        protocol::TPM_CC_NV_INCREMENT,
        &[protocol::TPM_RH_OWNER, index.get()],
        Some(&auth_command),
        &[],
        0,
        1,
    )?;
    verify_session_response(&mut session, owner_auth.as_bytes(), &response, protocol::TPM_CC_NV_INCREMENT)?;
    session.flush(tpm)?;
    Ok(())
}
