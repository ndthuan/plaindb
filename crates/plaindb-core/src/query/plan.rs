use std::collections::BTreeSet;
use std::ops::Bound;

use roaring::RoaringBitmap;
use serde_json::Value;

use super::filter::{Cond, Filter};
use crate::snapshot::CollectionSnapshot;

fn conjuncts<'a>(filter: &'a Filter, out: &mut Vec<&'a Filter>) {
    match filter {
        Filter::And(parts) => {
            for part in parts {
                conjuncts(part, out);
            }
        }
        other => out.push(other),
    }
}

fn lookup(collection: &CollectionSnapshot, path: &[String], cond: &Cond) -> Option<RoaringBitmap> {
    let index = collection.indexes.for_path(path)?;
    let mut found = match cond {
        Cond::Eq(value) if !value.is_array() => index.exact(value),
        Cond::In(values) if values.iter().all(|value| !value.is_array()) => {
            values.iter().fold(RoaringBitmap::new(), |found, value| {
                found | index.exact(value)
            })
        }
        Cond::Gt(bound) => index.range(Bound::Excluded(bound.clone()), Bound::Unbounded),
        Cond::Gte(bound) => index.range(Bound::Included(bound.clone()), Bound::Unbounded),
        Cond::Lt(bound) => index.range(Bound::Unbounded, Bound::Excluded(bound.clone())),
        Cond::Lte(bound) => index.range(Bound::Unbounded, Bound::Included(bound.clone())),
        Cond::Prefix(prefix) => index.prefix(prefix),
        _ => return None,
    };
    found |= index.unindexed();
    Some(found)
}

pub(crate) struct Candidates {
    pub ids: Vec<String>,
    pub residual: Option<Filter>,
}

const ID_FIELD: &str = "_id";

fn named_ids(parts: &[&Filter]) -> Option<Vec<String>> {
    parts.iter().find_map(|part| {
        let Filter::Field { path, cond } = part else {
            return None;
        };
        if path.len() != 1 || path[0] != ID_FIELD {
            return None;
        }
        match cond {
            Cond::Eq(Value::String(id)) => Some(vec![id.clone()]),
            Cond::In(values) => values
                .iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect::<Option<BTreeSet<String>>>()
                .map(|ids| ids.into_iter().collect()),
            _ => None,
        }
    })
}

fn covering(collection: &CollectionSnapshot, filter: &Filter) -> Option<RoaringBitmap> {
    match filter {
        Filter::And(parts) => parts
            .iter()
            .filter_map(|part| covering(collection, part))
            .reduce(|found, next| found & next),
        Filter::Or(parts) => parts
            .iter()
            .map(|part| covering(collection, part))
            .try_fold(RoaringBitmap::new(), |found, next| Some(found | next?)),
        Filter::Field { path, cond } => lookup(collection, path, cond),
        Filter::Not(_) => None,
        Filter::Text(query) => collection
            .indexes
            .text
            .as_ref()
            .map(|index| index.matching(query)),
    }
}

pub(crate) fn candidates(collection: &CollectionSnapshot, filter: &Filter) -> Option<Candidates> {
    let mut parts = Vec::new();
    conjuncts(filter, &mut parts);
    if let Some(ids) = named_ids(&parts) {
        return Some(Candidates {
            ids,
            residual: None,
        });
    }
    let found = covering(collection, filter)?;
    let has_text = collection.indexes.text.is_some()
        && parts.iter().any(|part| matches!(part, Filter::Text(_)));
    let residual = has_text.then(|| {
        Filter::And(
            parts
                .iter()
                .filter(|part| !matches!(part, Filter::Text(_)))
                .map(|part| (*part).clone())
                .collect(),
        )
    });
    Some(Candidates {
        ids: collection.indexes.ids(&found),
        residual,
    })
}
