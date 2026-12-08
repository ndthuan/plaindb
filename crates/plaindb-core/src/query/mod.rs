mod cursor;
mod filter;
mod order;
mod plan;

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::codec::Doc;
use crate::config::Limits;
use crate::error::{Error, ErrorCode, Result};
use crate::snapshot::{CollectionSnapshot, DocEntry};
use crate::store::{Store, Version};

pub use filter::{Cond, Filter, split_path};
pub(crate) use filter::{crosses_array, elements, terminals};
pub use order::{Key, compare};

pub const DEFAULT_LIMIT: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Asc,
    Desc,
}

#[derive(Debug, Clone, Default)]
pub struct Query {
    pub db: String,
    pub coll: String,
    pub filter: Value,
    pub sort: Vec<(String, Dir)>,
    pub limit: Option<u64>,
    pub cursor: Option<String>,
    pub fields: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FindResult {
    pub docs: Vec<(Doc, Version)>,
    pub next_cursor: Option<String>,
}

fn matched<'a>(
    collection: &'a CollectionSnapshot,
    filter: &Filter,
    limits: &Limits,
) -> Result<Vec<&'a DocEntry>> {
    let text = collection.indexes.text.as_ref().map(|index| &index.rule);
    if filter.has_text() && text.is_none() {
        return Err(Error::new(
            ErrorCode::InvalidQuery,
            "text search needs a text index: declare a text index on this collection",
        )
        .with_detail("reason", "no_text_index"));
    }
    if let Some(found) = plan::candidates(collection, filter) {
        let budget = Budget::new(limits);
        let verify = found.residual.as_ref().unwrap_or(filter);
        let mut kept = Vec::new();
        for (index, id) in found.ids.iter().enumerate() {
            budget.check(index)?;
            if let Some(entry) = collection.readable(id)
                && verify.matches(&entry.doc, text)
            {
                kept.push(entry);
            }
        }
        return Ok(kept);
    }
    let budget = Budget::new(limits);
    let mut found = Vec::new();
    for (index, (_, entry)) in collection.readable_docs().enumerate() {
        budget.check(index)?;
        if filter.matches(&entry.doc, text) {
            found.push(entry);
        }
    }
    Ok(found)
}

struct Budget {
    started: Instant,
    allowed: Option<Duration>,
    max_scan_ms: Option<u64>,
}

impl Budget {
    fn new(limits: &Limits) -> Self {
        Self {
            started: Instant::now(),
            allowed: limits.max_scan_ms.map(Duration::from_millis),
            max_scan_ms: limits.max_scan_ms,
        }
    }

    fn check(&self, index: usize) -> Result<()> {
        match self.allowed {
            Some(allowed) if index.is_multiple_of(64) && self.started.elapsed() >= allowed => {
                Err(Error::new(
                    ErrorCode::LimitExceeded,
                    "the scan took longer than the limit",
                )
                .with_detail("limit", "max_scan_ms")
                .with_detail("max", self.max_scan_ms))
            }
            _ => Ok(()),
        }
    }
}

fn sort_value(doc: &Map<String, Value>, path: &[String]) -> Value {
    let Some((first, rest)) = path.split_first() else {
        return Value::Null;
    };
    let mut current = doc.get(first);
    for part in rest {
        current = match current {
            Some(Value::Object(map)) => map.get(part),
            _ => None,
        };
    }
    current.cloned().unwrap_or(Value::Null)
}

fn project(doc: &Doc, fields: &[Vec<String>]) -> Doc {
    let mut out = Doc::new();
    if let Some(id) = doc.get("_id") {
        out.insert("_id".to_owned(), id.clone());
    }
    for path in fields {
        let Some((first, rest)) = path.split_first() else {
            continue;
        };
        let mut value = doc.get(first);
        for part in rest {
            value = match value {
                Some(Value::Object(map)) => map.get(part),
                _ => None,
            };
        }
        let Some(value) = value else { continue };
        let mut slot = out
            .entry(first.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        if rest.is_empty() {
            *slot = value.clone();
            continue;
        }
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        for (index, part) in rest.iter().enumerate() {
            let Value::Object(map) = slot else { break };
            let leaf = index + 1 == rest.len();
            slot = map.entry(part.clone()).or_insert_with(|| {
                if leaf {
                    value.clone()
                } else {
                    Value::Object(Map::new())
                }
            });
        }
    }
    out
}

fn compare_keys(left: &[Value], right: &[Value], sort: &[(Vec<String>, Dir)]) -> Ordering {
    for (index, (_, dir)) in sort.iter().enumerate() {
        let ordering = compare(&left[index], &right[index]);
        let ordering = match dir {
            Dir::Asc => ordering,
            Dir::Desc => ordering.reverse(),
        };
        if ordering.is_ne() {
            return ordering;
        }
    }
    compare(&left[sort.len()], &right[sort.len()])
}

fn entry_keys(entry: &DocEntry, sort: &[(Vec<String>, Dir)]) -> Vec<Value> {
    let mut keys: Vec<Value> = sort
        .iter()
        .map(|(path, _)| sort_value(&entry.doc, path))
        .collect();
    keys.push(entry.doc.get("_id").cloned().unwrap_or(Value::Null));
    keys
}

impl Store {
    pub fn find(&self, query: Query) -> Result<FindResult> {
        let filter = Filter::parse(&query.filter)?;
        let mut sort = Vec::new();
        for (path, dir) in &query.sort {
            sort.push((filter::split_path(path)?, *dir));
        }
        let fields = match &query.fields {
            Some(fields) => Some(
                fields
                    .iter()
                    .map(|path| filter::split_path(path))
                    .collect::<Result<Vec<_>>>()?,
            ),
            None => None,
        };
        let query_hash = cursor::query_hash(&query.filter, &query.sort);
        let after = match &query.cursor {
            Some(text) => Some(cursor::decode(text, sort.len() + 1, &query_hash)?),
            None => None,
        };
        if query.limit == Some(0) {
            return Err(Error::new(
                ErrorCode::InvalidQuery,
                "the limit must be positive",
            ));
        }
        let cap = self.config.load().limits.max_results;
        let limit = query
            .limit
            .unwrap_or(DEFAULT_LIMIT)
            .min(cap.unwrap_or(u64::MAX));
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        self.with_collection(&query.db, &query.coll, |collection| {
            let found = matched(collection, &filter, &self.config.load().limits)?;
            let keyed: Vec<(Vec<Value>, &DocEntry)> = found
                .into_iter()
                .map(|entry| (entry_keys(entry, &sort), entry))
                .filter(|(keys, _)| {
                    after
                        .as_ref()
                        .is_none_or(|after| compare_keys(keys, after, &sort).is_gt())
                })
                .collect();
            let more = keyed.len() > limit;
            let keyed = order::first_sorted(keyed, limit, |left, right| {
                compare_keys(&left.0, &right.0, &sort)
            });
            let next_cursor = match keyed.last() {
                Some((keys, _)) if more => Some(cursor::encode(keys, &query_hash)),
                _ => None,
            };
            let docs = keyed
                .into_iter()
                .map(|(_, entry)| {
                    let doc = match &fields {
                        Some(fields) => project(&entry.doc, fields),
                        None => (*entry.doc).clone(),
                    };
                    (doc, entry.version.clone())
                })
                .collect();
            Ok(FindResult { docs, next_cursor })
        })
    }

    pub fn candidate_count(&self, db: &str, coll: &str, filter: &Value) -> Result<Option<u64>> {
        let filter = Filter::parse(filter)?;
        self.with_collection(db, coll, |collection| {
            Ok(plan::candidates(collection, &filter)
                .map(|found| u64::try_from(found.ids.len()).unwrap_or(u64::MAX)))
        })
    }

    pub fn count(&self, db: &str, coll: &str, filter: &Value) -> Result<u64> {
        let filter = Filter::parse(filter)?;
        self.with_collection(db, coll, |collection| {
            let found = matched(collection, &filter, &self.config.load().limits)?;
            Ok(u64::try_from(found.len()).unwrap_or(u64::MAX))
        })
    }

    pub fn count_by(
        &self,
        db: &str,
        coll: &str,
        path: &str,
        filter: &Value,
    ) -> Result<Vec<(Value, u64)>> {
        let filter = Filter::parse(filter)?;
        let path = filter::split_path(path)?;
        self.with_collection(db, coll, |collection| {
            let found = matched(collection, &filter, &self.config.load().limits)?;
            let mut groups: BTreeMap<Key, u64> = BTreeMap::new();
            for entry in found {
                let held: BTreeSet<Key> = filter::elements(&entry.doc, &path)
                    .into_iter()
                    .map(|value| Key(value.clone()))
                    .collect();
                for key in held {
                    *groups.entry(key).or_default() += 1;
                }
            }
            Ok(groups
                .into_iter()
                .map(|(key, count)| (key.0, count))
                .collect())
        })
    }

    pub fn distinct(&self, db: &str, coll: &str, path: &str, filter: &Value) -> Result<Vec<Value>> {
        let filter = Filter::parse(filter)?;
        let path = filter::split_path(path)?;
        self.with_collection(db, coll, |collection| {
            let found = matched(collection, &filter, &self.config.load().limits)?;
            let mut values = BTreeSet::new();
            for entry in found {
                for value in filter::elements(&entry.doc, &path) {
                    values.insert(Key(value.clone()));
                }
            }
            Ok(values.into_iter().map(|key| key.0).collect())
        })
    }
}
