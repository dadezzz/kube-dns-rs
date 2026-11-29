pub mod ipnet;
pub mod name;
pub mod trie;

use std::{
    borrow::Cow,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use hickory_server::{
    proto::{
        ProtoError,
        op::{LowerQuery, Message, ResponseCode},
        rr::{self, Name, RData, RecordSet, RecordType, TSigResponseContext, domain::IntoLabel},
    },
    server::Request,
    zone_handler::{AuthLookup, LookupControlFlow, LookupError, LookupOptions, LookupRecords},
};

/// Extracts the single query of a request.
///
/// `Catalog` answers `FormErr` to any request that doesn't carry exactly one
/// question *before* consulting a zone handler, so `search` is only ever called
/// with a single query. Handlers therefore don't need to aggregate per-query
/// results: they run `lookup` once. A multi-question request is reported as an
/// error in release builds and trips an assertion in debug builds.
pub fn single_query(
    request: &Request,
) -> Result<&LowerQuery, (LookupControlFlow<AuthLookup>, Option<TSigResponseContext>)> {
    match request.queries.queries() {
        [query] => Ok(query),
        queries => {
            let count = queries.len();
            debug_assert_eq!(count, 1, "the catalog only searches one query at a time");

            tracing::error!("zone handler searched with {count} queries");
            Err((
                LookupControlFlow::Break(Err(LookupError::BadQueryCount(count))),
                None,
            ))
        }
    }
}

/// Merges the lookups of one or more zone handlers into a single response.
///
/// Used by the `DnsRecord` `CNAME` handling, where the `CNAME` record and the
/// records of its target have to end up in the same answer. Any error aborts the
/// merge and drops the records collected so far.
///
/// The result is an [`AuthLookup::Response`] (not [`AuthLookup::Resolved`]):
/// `Resolved` is only meaningful for `ZoneType::External` handlers, for which the
/// catalog keeps all three sections. Handlers with a `ZoneType::Primary` zone are
/// answered by the catalog's authoritative response builder, which re-emits the
/// answer and additional sections and drops authorities.
#[must_use]
pub fn merge_lookups(lookups: Vec<LookupControlFlow<AuthLookup>>) -> LookupControlFlow<AuthLookup> {
    let mut message = Message::query().into_response();

    for result in lookups {
        match result {
            LookupControlFlow::Continue(Ok(lookup)) | LookupControlFlow::Break(Ok(lookup)) => {
                append_lookup(&mut message, &lookup);
            }
            LookupControlFlow::Continue(Err(e)) | LookupControlFlow::Break(Err(e)) => {
                tracing::warn!("resolving query: {e:?}");
                return LookupControlFlow::Break(Err(e));
            }
            LookupControlFlow::Skip => {}
        }
    }

    LookupControlFlow::Continue(Ok(AuthLookup::Response(message)))
}

/// Copies all three sections of `lookup` into `message`.
fn append_lookup(message: &mut Message, lookup: &AuthLookup) {
    // A resolved lookup keeps its sections to itself, so it can't go through the
    // accessors used below.
    if let AuthLookup::Resolved(resolved) = lookup {
        message.add_answers(resolved.answers().iter().cloned());
        message.add_authorities(resolved.authorities().iter().cloned());
        message.add_additionals(resolved.additionals().iter().cloned());
        return;
    }

    message.add_answers(lookup.into_iter().cloned());

    if let Some(authorities) = lookup.authorities() {
        message.add_authorities(authorities.cloned());
    }

    if let Some(additionals) = lookup.additionals() {
        message.add_additionals(additionals.cloned());
    }
}

#[must_use]
pub fn new_a_record_set<N, I>(name: N, addresses: I, ttl: u32) -> Option<RecordSet>
where
    N: Into<Name>,
    I: IntoIterator<Item = Ipv4Addr>,
{
    let mut record_set = RecordSet::with_ttl(name.into(), RecordType::A, ttl);

    addresses
        .into_iter()
        .map(|ip| rr::RData::A(rr::rdata::A(ip)))
        .for_each(|rdata| {
            record_set.add_rdata(rdata);
        });

    if record_set.is_empty() {
        None
    } else {
        Some(record_set)
    }
}

#[must_use]
pub fn new_aaaa_record_set<N, I>(name: N, addresses: I, ttl: u32) -> Option<RecordSet>
where
    N: Into<Name>,
    I: IntoIterator<Item = Ipv6Addr>,
{
    let mut record_set = RecordSet::with_ttl(name.into(), RecordType::AAAA, ttl);

    addresses
        .into_iter()
        .map(|ip| rr::RData::AAAA(rr::rdata::AAAA(ip)))
        .for_each(|rdata| {
            record_set.add_rdata(rdata);
        });

    if record_set.is_empty() {
        None
    } else {
        Some(record_set)
    }
}

pub fn add_rdata_to_record_set<I>(record_set: &mut RecordSet, rdata: I)
where
    I: IntoIterator<Item = RData>,
{
    for d in rdata {
        record_set.add_rdata(d);
    }
}

#[must_use]
pub fn new_record_set<N, I>(name: N, rtype: RecordType, ttl: u32, rdata: I) -> RecordSet
where
    N: Into<Name>,
    I: IntoIterator<Item = RData>,
{
    let mut record_set = RecordSet::with_ttl(name.into(), rtype, ttl);
    add_rdata_to_record_set(&mut record_set, rdata);
    record_set
}

#[must_use]
pub const fn break_with_nxdomain() -> LookupControlFlow<AuthLookup> {
    LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
}

#[must_use]
pub fn continue_with_recordset(
    lookup_options: LookupOptions,
    answers: Vec<RecordSet>,
    additionals: Option<Vec<RecordSet>>,
) -> LookupControlFlow<AuthLookup> {
    let answers = LookupRecords::many(lookup_options, answers.into_iter().map(Arc::new).collect());
    let additionals = additionals
        .map(|rs| LookupRecords::many(lookup_options, rs.into_iter().map(Arc::new).collect()));

    LookupControlFlow::Continue(Ok(AuthLookup::answers(answers, additionals)))
}

#[must_use]
pub fn name_to_path(name: &Name) -> Vec<Cow<'_, str>> {
    name.iter()
        .map(|l| String::from_utf8_lossy(l))
        .rev()
        .collect()
}

pub fn name_from_path<I, D, L>(labels: I) -> Result<Name, ProtoError>
where
    I: IntoIterator<IntoIter = D>,
    D: DoubleEndedIterator<Item = L>,
    L: IntoLabel,
{
    Name::from_labels(labels.into_iter().rev())
}
