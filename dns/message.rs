//! DNS query construction and response validation.

use std::{
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use small_collections::SmallVec;

use crate::{
    Error,
    https::{HttpsRecord, parse_https_record},
    wire::{A, AAAA, CNAME, DNSClass, Message, MessageType, Name, OpCode, Query, RData, RecordType, SOA},
};

const EDNS_PAYLOAD: u16 = 1232;

/// Maximum number of addresses returned for one A/AAAA lookup.
pub(crate) const MAX_ADDRESSES: usize = 32;

/// Maximum CNAME hops followed inside a single response.
const MAX_INLINE_CHAIN: usize = 8;

/// Maximum service-mode HTTPS records parsed from one response.
const MAX_HTTPS_CANDIDATES: usize = 64;

/// A validated DNS response and its cache lifetime.
#[derive(Clone, Debug)]
pub(crate) struct Lookup {
    pub(crate) message: Arc<Message>,
    pub(crate) negative: bool,
    /// Receive time adjusted by the HTTP `Age` header for DoH responses.
    pub(crate) received: Instant,
    /// The owner name of the final answer after following inline CNAMEs.
    pub(crate) final_name: Name,
    /// Whether the response contains an answer of the requested type.
    pub(crate) found: bool,
    /// The next CNAME/alias target when no answer of the requested type exists.
    pub(crate) next: Option<Name>,
}

/// The result of following an in-message CNAME chain.
pub(crate) struct Chain {
    pub(crate) final_name: Name,
    pub(crate) found: bool,
    pub(crate) next: Option<Name>,
    pub(crate) ttl: Option<Duration>,
}

/// Follows CNAME records inside one response, accepting only records owned by
/// the name currently being resolved and only from the IN class.
///
/// This prevents unrelated answer records from being used as the result or as a
/// redirect. If the chain leaves the message, `next` names the target that the
/// caller must query separately.
pub(crate) fn follow_chain(message: &Message, start: &Name, record_type: RecordType) -> Chain {
    let mut current = start.clone();
    let mut last_cname = None;
    let mut ttl = None;
    let mut seen: SmallVec<Name, 8> = SmallVec::new();
    seen.push(current.clone());

    for _ in 0..MAX_INLINE_CHAIN {
        if record_type != RecordType::CNAME
            && let Some((target, record_ttl)) = find_cname(message, &current)
        {
            ttl = min_ttl(ttl, record_ttl);
            last_cname = Some(target.clone());
            if target == current || seen.iter().any(|name| name == &target) {
                let next = target.clone();
                return Chain {
                    final_name: target,
                    found: false,
                    next: Some(next),
                    ttl,
                };
            }
            seen.push(target.clone());
            current = target;
            continue;
        }

        if let Some(record_ttl) = find_type_ttl(message, &current, record_type) {
            ttl = min_ttl(ttl, record_ttl);
            return Chain {
                final_name: current,
                found: true,
                next: None,
                ttl,
            };
        }

        break;
    }

    Chain {
        final_name: current,
        found: false,
        next: last_cname,
        ttl,
    }
}

fn min_ttl(current: Option<Duration>, ttl: u32) -> Option<Duration> {
    let ttl = Duration::from_secs(u64::from(ttl));
    Some(current.map_or(ttl, |current| current.min(ttl)))
}

fn owned_in<'a>(message: &'a Message, name: &'a Name) -> impl Iterator<Item = &'a crate::wire::Record> + 'a {
    message
        .answers
        .iter()
        .filter(move |record| &record.name == name && record.dns_class == DNSClass::IN)
}

fn find_cname(message: &Message, name: &Name) -> Option<(Name, u32)> {
    owned_in(message, name).find_map(|record| match &record.data {
        RData::CNAME(CNAME(target)) => Some((target.clone(), record.ttl)),
        _ => None,
    })
}

fn find_type_ttl(message: &Message, name: &Name, record_type: RecordType) -> Option<u32> {
    if record_type == RecordType::ANY {
        return owned_in(message, name).map(|record| record.ttl).min();
    }
    owned_in(message, name)
        .filter(|record| record.record_type() == record_type)
        .map(|record| record.ttl)
        .min()
}

/// Exercises the response inspection paths used by the resolver with arbitrary
/// wire bytes. Hidden and only compiled for fuzzing.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn __fuzz_inspect(bytes: &[u8], name: &str, record_type: RecordType) -> Option<(usize, usize, bool)> {
    let message = Message::from_vec(bytes).ok()?;
    let mut name = Name::from_utf8(name).ok()?;
    name.set_fqdn(true);
    let chain = follow_chain(&message, &name, record_type);
    let addresses = addresses_for(&message, &chain.final_name, record_type);
    let (_, records) = https_records(&message, &chain.final_name);
    Some((addresses.len(), records.len(), chain.found))
}

pub(crate) fn build_query(
    name: &Name,
    record_type: RecordType,
    options: &crate::config::ResolverOptions,
    zero_id: bool,
) -> Result<(u16, Vec<u8>), Error> {
    let mut message = Message::query();
    message.metadata.recursion_desired = options.recursion_desired;
    message.add_query(Query::query(name.clone(), record_type));
    if options.edns0 {
        let mut edns = crate::wire::Edns::new();
        edns.set_max_payload(EDNS_PAYLOAD);
        message.set_edns(edns);
    }
    message.metadata.id = if zero_id {
        0
    } else {
        let mut bytes = [0u8; 2];
        getrandom::fill(&mut bytes).map_err(|error| Error::Random(error.to_string()))?;
        let id = u16::from_be_bytes(bytes);
        // Zero is a valid ID, but avoiding it keeps the identifier space dense
        // and makes accidental "unset ID" mistakes easier to spot.
        if id == 0 { 1 } else { id }
    };
    let id = message.metadata.id;
    let bytes = message.to_vec()?;
    Ok((id, bytes))
}

pub(crate) fn validate_response(
    bytes: &[u8],
    id: u16,
    name: &Name,
    record_type: RecordType,
    max_size: usize,
) -> Result<Message, Error> {
    if bytes.len() > max_size {
        return Err(Error::MessageTooLarge {
            limit: max_size,
        });
    }
    let message = Message::from_vec(bytes)?;
    if message.metadata.id != id {
        return Err(Error::IdMismatch);
    }
    if message.metadata.message_type != MessageType::Response || message.metadata.op_code != OpCode::Query {
        return Err(Error::QuestionMismatch);
    }
    // Accept exactly one question. Some servers append a second question; that
    // makes it ambiguous which question the answer belongs to.
    if message.queries.len() != 1 {
        return Err(Error::QuestionMismatch);
    }
    let query = &message.queries[0];
    if query.query_type != record_type || query.query_class != DNSClass::IN || &query.name != name {
        return Err(Error::QuestionMismatch);
    }
    Ok(message)
}

/// Returns the addresses for the final answer owned by `name`.
///
/// Only records of the requested address family and the IN class are accepted,
/// duplicates are removed, and the result is capped at [`MAX_ADDRESSES`].
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn addresses_for(message: &Message, name: &Name, record_type: RecordType) -> Vec<IpAddr> {
    let mut addresses = Vec::with_capacity(message.answers.len().min(MAX_ADDRESSES));
    addresses_for_into(message, name, record_type, &mut addresses);
    addresses
}

/// Appends matching addresses to `addresses`, preserving the deduplication and
/// cap applied by [`addresses_for`].
pub(crate) fn addresses_for_into(message: &Message, name: &Name, record_type: RecordType, addresses: &mut Vec<IpAddr>) {
    for record in owned_in(message, name) {
        let address = match (&record.data, record_type) {
            (RData::A(A(address)), RecordType::A) => IpAddr::V4(*address),
            (RData::AAAA(AAAA(address)), RecordType::AAAA) => IpAddr::V6(*address),
            _ => continue,
        };
        if !addresses.contains(&address) {
            addresses.push(address);
            if addresses.len() >= MAX_ADDRESSES {
                break;
            }
        }
    }
}

/// Returns HTTPS service bindings owned by `name`, plus an alias-mode target.
pub(crate) fn https_records(message: &Message, name: &Name) -> (Option<Name>, Vec<HttpsRecord>) {
    // Alias mode wins over all service records, regardless of wire order.
    if let Some(alias) = owned_in(message, name).find_map(|record| match &record.data {
        RData::HTTPS(https) if https.svc_priority == 0 => Some(https.target_name.clone()),
        _ => None,
    }) {
        return (Some(alias), Vec::new());
    }

    let records = owned_in(message, name)
        .filter_map(|record| match &record.data {
            RData::HTTPS(https) if https.svc_priority != 0 => parse_https_record(https),
            _ => None,
        })
        .take(MAX_HTTPS_CANDIDATES)
        .collect();
    (None, records)
}

pub(crate) fn adjust_ttls(message: &mut Message, elapsed: Duration) {
    let elapsed = u32::try_from(elapsed.as_secs()).unwrap_or(u32::MAX);
    for record in message
        .answers
        .iter_mut()
        .chain(message.authorities.iter_mut())
        .chain(message.additionals.iter_mut())
    {
        record.ttl = record.ttl.saturating_sub(elapsed);
    }
}

pub(crate) fn negative_ttl(message: &Message, name: &Name) -> Option<Duration> {
    message
        .authorities
        .iter()
        .filter_map(|record| match &record.data {
            RData::SOA(SOA {
                minimum, ..
            }) if record.dns_class == DNSClass::IN && record.name.is_subdomain_of(name) => {
                Some(Duration::from_secs(u64::from(record.ttl.min(*minimum))))
            }
            _ => None,
        })
        .min()
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;
    use crate::wire::{A, CNAME, Record, ResponseCode};

    fn name(value: &str) -> Name {
        let mut name = Name::from_utf8(value).unwrap();
        name.set_fqdn(true);
        name
    }

    #[test]
    fn builds_valid_query() {
        let name = name("example.com");
        let options = crate::config::ResolverOptions::default();
        let (id, bytes) = build_query(&name, RecordType::A, &options, false).unwrap();
        assert_ne!(id, 0);
        let message = Message::from_vec(&bytes).unwrap();
        assert_eq!(message.metadata.id, id);
        assert_eq!(message.queries.len(), 1);
        assert_eq!(message.queries[0].name, name);
        assert!(message.edns.is_some());
    }

    #[test]
    fn doh_uses_zero_id() {
        let name = name("example.com");
        let options = crate::config::ResolverOptions::default();
        let (id, bytes) = build_query(&name, RecordType::A, &options, true).unwrap();
        assert_eq!(id, 0);
        assert_eq!(Message::from_vec(&bytes).unwrap().metadata.id, 0);
    }

    #[test]
    fn merges_edns_extended_rcode() {
        let mut message = Message::response(1, OpCode::Query);
        message.metadata.response_code = ResponseCode::BADVERS;
        message.set_edns(crate::wire::Edns::new());
        let parsed = Message::from_vec(&message.to_vec().unwrap()).unwrap();
        assert_eq!(u16::from(parsed.metadata.response_code), 16);
    }

    #[test]
    fn rejects_wrong_id() {
        let name = name("example.com");
        let options = crate::config::ResolverOptions::default();
        let (_, bytes) = build_query(&name, RecordType::A, &options, false).unwrap();
        assert!(matches!(
            validate_response(&bytes, 0xFFFF, &name, RecordType::A, 4096),
            Err(Error::IdMismatch)
        ));
    }

    #[test]
    fn rejects_multiple_questions() {
        let query_name = name("example.com");
        let options = crate::config::ResolverOptions::default();
        let (id, bytes) = build_query(&query_name, RecordType::A, &options, false).unwrap();
        let mut message = Message::from_vec(&bytes).unwrap();
        message.metadata.message_type = MessageType::Response;
        message.add_query(Query::query(name("other.test."), RecordType::A));
        assert!(matches!(
            validate_response(&message.to_vec().unwrap(), id, &query_name, RecordType::A, 4096),
            Err(Error::QuestionMismatch)
        ));
    }

    #[test]
    fn only_matching_owner_and_family_are_returned() {
        let message = response_with_answers(vec![
            Record::from_rdata(name("example.test."), 60, RData::A(A(Ipv4Addr::new(192, 0, 2, 1)))),
            Record::from_rdata(name("other.test."), 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 9)))),
            Record::from_rdata(name("example.test."), 60, RData::AAAA(AAAA(std::net::Ipv6Addr::LOCALHOST))),
        ]);

        assert_eq!(
            addresses_for(&message, &name("example.test."), RecordType::A),
            vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))]
        );
        assert_eq!(
            addresses_for(&message, &name("example.test."), RecordType::AAAA),
            vec![IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)]
        );
    }

    #[test]
    fn follows_only_owned_cnames() {
        let message = response_with_answers(vec![
            Record::from_rdata(name("example.test."), 60, RData::CNAME(CNAME(name("alias.test.")))),
            Record::from_rdata(name("alias.test."), 30, RData::A(A(Ipv4Addr::new(192, 0, 2, 2)))),
            Record::from_rdata(name("unrelated.test."), 60, RData::A(A(Ipv4Addr::new(203, 0, 113, 9)))),
        ]);

        let chain = follow_chain(&message, &name("example.test."), RecordType::A);
        assert!(chain.found);
        assert_eq!(chain.final_name, name("alias.test."));
        assert_eq!(chain.ttl, Some(Duration::from_secs(30)));
        assert_eq!(
            addresses_for(&message, &chain.final_name, RecordType::A),
            vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2))]
        );
    }

    #[test]
    fn unowned_cname_does_not_redirect() {
        let message = response_with_answers(vec![Record::from_rdata(
            name("other.test."),
            60,
            RData::CNAME(CNAME(name("attacker.test."))),
        )]);
        let chain = follow_chain(&message, &name("example.test."), RecordType::A);
        assert!(!chain.found);
        assert!(chain.next.is_none());
    }

    #[test]
    fn self_cname_is_reported_as_a_redirect() {
        let message = response_with_answers(vec![Record::from_rdata(
            name("example.test."),
            60,
            RData::CNAME(CNAME(name("example.test."))),
        )]);
        let chain = follow_chain(&message, &name("example.test."), RecordType::A);
        assert!(!chain.found);
        assert_eq!(chain.next, Some(name("example.test.")));
    }

    #[test]
    fn negative_ttl_ignores_unrelated_soa() {
        let mut message = Message::response(1, OpCode::Query);
        message.add_authority(Record::from_rdata(
            name("other.test."),
            60,
            RData::SOA(SOA {
                mname: name("ns.other.test."),
                rname: name("hostmaster.other.test."),
                serial: 1,
                refresh: 60,
                retry: 60,
                expire: 60,
                minimum: 60,
            }),
        ));
        assert_eq!(negative_ttl(&message, &name("example.test.")), None);
    }

    fn response_with_answers(answers: Vec<Record>) -> Message {
        let mut message = Message::response(1, OpCode::Query);
        message.metadata.message_type = MessageType::Response;
        message.add_query(Query::query(name("example.test."), RecordType::A));
        for answer in answers {
            message.add_answer(answer);
        }
        message
    }
}
