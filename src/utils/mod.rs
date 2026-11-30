pub mod ipnet;
pub mod name;
pub mod trie;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use hickory_server::{
    proto::{
        ProtoError,
        op::{LowerQuery, Message, ResponseCode},
        rr::{
            self, LowerName, Name, RData, RecordSet, RecordType, TSigResponseContext,
            domain::IntoLabel,
        },
    },
    server::Request,
    zone_handler::{
        AuthLookup, Catalog, LookupControlFlow, LookupError, LookupOptions, LookupRecords,
    },
};

pub type SearchResult = (LookupControlFlow<AuthLookup>, Option<TSigResponseContext>);

/// Extracts the single query of a request.
///
/// `Catalog` answers `FormErr` to any request that doesn't carry exactly one
/// question *before* consulting a zone handler, so `search` is only ever called
/// with a single query. Handlers therefore don't need to aggregate per-query
/// results: they run `lookup` once. A multi-question request is reported as an
/// error in release builds and trips an assertion in debug builds.
///
/// clippy suggested to Box the error variant since it would generate a very
/// large type. Also it's on the cold path so the allocation cost is minimal.
pub fn single_query(request: &Request) -> &LowerQuery {
    match request.queries.queries() {
        [query] => query,
        _ => unreachable!("the catalog only searches one query at a time"),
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
pub fn continue_with_recordsets<I, J>(
    lookup_options: LookupOptions,
    answers: I,
    additionals: J,
) -> LookupControlFlow<AuthLookup>
where
    I: IntoIterator<Item = RecordSet>,
    J: IntoIterator<Item = RecordSet>,
{
    let answers_vec: Vec<_> = answers.into_iter().map(Arc::new).collect();
    let answers = LookupRecords::many(lookup_options, answers_vec);

    let additionals_vec: Vec<_> = additionals.into_iter().map(Arc::new).collect();
    let additionals = (!additionals_vec.is_empty())
        .then_some(LookupRecords::many(lookup_options, additionals_vec));

    LookupControlFlow::Continue(Ok(AuthLookup::answers(answers, additionals)))
}

/// Default TTL for Kubernetes-derived records.
pub const TTL: u32 = 30;

/// Returns the CNAME rdata and its target, if `rdata_by_type` contains a CNAME.
#[must_use]
pub fn cname_target(
    rdata_by_type: &HashMap<RecordType, Vec<RData>>,
) -> Option<(&RData, LowerName)> {
    let rdata = rdata_by_type.get(&RecordType::CNAME)?.first()?;
    let RData::CNAME(rr::rdata::CNAME(name)) = rdata else {
        return None;
    };

    let mut target = LowerName::new(name);
    target.set_fqdn(true);

    Some((rdata, target))
}

/// Builds the answer for a single CNAME RR.
#[must_use]
pub fn cname_lookup(
    name: &LowerName,
    rdata: RData,
    lookup_options: LookupOptions,
) -> LookupControlFlow<AuthLookup> {
    continue_with_recordsets(
        lookup_options,
        [new_record_set(name, RecordType::CNAME, TTL, [rdata])],
        [],
    )
}

/// Adds the rdata matching `query_type` to `records`, keyed by record type.
pub fn add_record_sets(
    records: &mut HashMap<RecordType, RecordSet>,
    name: &LowerName,
    rdata_by_type: &HashMap<RecordType, Vec<RData>>,
    query_type: RecordType,
    ttl: u32,
) {
    for (rtype, rdata) in rdata_by_type
        .iter()
        .filter(|(rtype, _)| query_type == RecordType::ANY || **rtype == query_type)
    {
        records
            .entry(*rtype)
            .and_modify(|record_set| {
                add_rdata_to_record_set(record_set, rdata.iter().cloned());
            })
            .or_insert_with(|| new_record_set(name, *rtype, ttl, rdata.iter().cloned()));
    }
}

/// What the chain walker should do with the current CNAME target.
pub enum CnameChainStep {
    /// The name is a CNAME; continue at the target.
    Cname(RData, LowerName),
    /// The name has terminal records; the lookup is already built.
    Terminal(LookupControlFlow<AuthLookup>),
    /// Resolve the name through the catalog (blocker/resolver/other zones).
    External,
    /// The name does not exist; drop the partial chain and answer NXDOMAIN.
    Missing,
}

/// Outcome of [`follow_cname_chain`].
pub enum CnameChainResult {
    /// The whole chain was resolved locally.
    Complete(LookupControlFlow<AuthLookup>),
    /// The chain reached a name that must be resolved through the catalog.
    External {
        target: LowerName,
        lookups: Vec<LookupControlFlow<AuthLookup>>,
    },
}

/// Follows a CNAME chain, adding each CNAME RR to the answer and detecting
/// loops. The caller only has to decide what the current target is.
#[must_use]
pub fn follow_cname_chain<F>(
    query_name: &LowerName,
    mut current: LowerName,
    lookup_options: LookupOptions,
    initial_cname: RData,
    mut step: F,
) -> CnameChainResult
where
    F: FnMut(&LowerName) -> CnameChainStep,
{
    let mut lookups = vec![cname_lookup(query_name, initial_cname, lookup_options)];
    let mut visited = HashSet::from([query_name.clone()]);

    loop {
        if !visited.insert(current.clone()) {
            return CnameChainResult::Complete(LookupControlFlow::Break(Err(
                LookupError::ResponseCode(ResponseCode::ServFail),
            )));
        }

        match step(&current) {
            CnameChainStep::Cname(rdata, next) => {
                lookups.push(cname_lookup(&current, rdata, lookup_options));
                current = next;
            }
            CnameChainStep::Terminal(lookup) => {
                lookups.push(lookup);
                return CnameChainResult::Complete(merge_lookups(lookups));
            }
            CnameChainStep::External => {
                return CnameChainResult::External {
                    target: current,
                    lookups,
                };
            }
            CnameChainStep::Missing => {
                return CnameChainResult::Complete(LookupControlFlow::Break(Err(
                    LookupError::ResponseCode(ResponseCode::NXDomain),
                )));
            }
        }
    }
}

/// Resolves a CNAME target through the catalog, stopping at the first handler
/// that breaks the lookup chain.
pub async fn follow_external(
    catalog: &Catalog,
    target: LowerName,
    query_type: RecordType,
    lookup_options: LookupOptions,
    mut lookups: Vec<LookupControlFlow<AuthLookup>>,
) -> LookupControlFlow<AuthLookup> {
    if let Some(handlers) = catalog.find(&target) {
        // Lookups are sequential so a blocker NXDOMAIN prevents a needless
        // upstream query.
        for handler in handlers {
            let lookup = handler
                .lookup(&target, query_type, None, lookup_options)
                .await;

            let is_break = lookup.is_break();
            lookups.push(lookup);

            if is_break {
                break;
            }
        }
    }

    merge_lookups(lookups)
}

#[must_use]
pub fn name_to_path(name: &Name) -> Vec<Cow<'_, str>> {
    name.iter()
        .map(|l| String::from_utf8_lossy(l))
        .rev()
        .collect()
}

/// Creates a name from an iterator of labels.
///
/// # Errors
///
/// Returns error if hickory cannot convert the labels.
pub fn name_from_path<I, D, L>(labels: I) -> Result<Name, ProtoError>
where
    I: IntoIterator<IntoIter = D>,
    D: DoubleEndedIterator<Item = L>,
    L: IntoLabel,
{
    Name::from_labels(labels.into_iter().rev())
}

/// Creates a fully qualified [`LowerName`] from labels, in DNS order, under
/// `origin`.
///
/// # Errors
///
/// Returns an error if the labels cannot form a name.
pub fn append_labels(domain: &LowerName, labels: &[&str]) -> Result<LowerName, ProtoError> {
    // `name_from_path` expects the labels in path order (top-level label
    // first), so walk our DNS-ordered labels backwards.
    let path = name_to_path(domain)
        .into_iter()
        .map(Cow::into_owned)
        .chain(labels.iter().rev().map(|label| (*label).to_owned()));

    Ok(LowerName::new(&name_from_path(path)?))
}
