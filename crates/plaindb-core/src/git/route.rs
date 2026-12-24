use std::collections::{HashMap, HashSet};

use gix::ObjectId;

use super::git_error;
use crate::error::Result;

type Parents = HashMap<ObjectId, Vec<ObjectId>>;

struct Stop {
    id: ObjectId,
    commits_from_base: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Step {
    pub target: ObjectId,
    pub commits: u64,
    pub smallest: bool,
    pub last: bool,
}

pub(super) struct Route {
    stops: Vec<Stop>,
    landed: usize,
}

fn missing_commits(
    repo: &gix::Repository,
    head: ObjectId,
    base: Option<ObjectId>,
) -> Result<Parents> {
    let mut parents = Parents::new();
    for item in repo
        .rev_walk([head])
        .with_hidden(base)
        .all()
        .map_err(git_error)?
    {
        let info = item.map_err(git_error)?;
        parents.insert(info.id, info.parent_ids.iter().copied().collect());
    }
    Ok(parents)
}

fn descendants(parents: &Parents, base: ObjectId) -> HashSet<ObjectId> {
    let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    for (id, of) in parents {
        for parent in of {
            children.entry(*parent).or_default().push(*id);
        }
    }
    let mut found = HashSet::new();
    let mut waiting = vec![base];
    while let Some(id) = waiting.pop() {
        for child in children.get(&id).into_iter().flatten() {
            if found.insert(*child) {
                waiting.push(*child);
            }
        }
    }
    found
}

fn take_ancestors(parents: &mut Parents, id: ObjectId) -> u64 {
    let mut taken = 0;
    let mut waiting = vec![id];
    while let Some(id) = waiting.pop() {
        if let Some(of) = parents.remove(&id) {
            taken += 1;
            waiting.extend(of);
        }
    }
    taken
}

impl Route {
    pub(super) fn find(
        repo: &gix::Repository,
        head: ObjectId,
        base: Option<ObjectId>,
    ) -> Result<Option<Self>> {
        if base == Some(head) {
            return Ok(Some(Self {
                stops: Vec::new(),
                landed: 0,
            }));
        }
        if base.is_some_and(|id| !repo.has_object(id)) {
            return Ok(None);
        }
        let mut parents = missing_commits(repo, head, base)?;
        let fast_forwards = match base {
            Some(base) => descendants(&parents, base),
            None => parents.keys().copied().collect(),
        };
        if !fast_forwards.contains(&head) {
            return Ok(None);
        }
        let mut line = vec![head];
        let mut current = head;
        while let Some(parent) = parents
            .get(&current)
            .and_then(|of| of.iter().find(|id| fast_forwards.contains(*id)))
        {
            current = *parent;
            line.push(current);
        }
        let mut commits_from_base = 0;
        let stops = line
            .into_iter()
            .rev()
            .map(|id| {
                commits_from_base += take_ancestors(&mut parents, id);
                Stop {
                    id,
                    commits_from_base,
                }
            })
            .collect();
        Ok(Some(Self { stops, landed: 0 }))
    }

    fn landed_commits(&self) -> u64 {
        self.landed
            .checked_sub(1)
            .map_or(0, |last| self.stops[last].commits_from_base)
    }

    pub(super) fn commits_left(&self) -> u64 {
        self.stops
            .last()
            .map_or(0, |stop| stop.commits_from_base - self.landed_commits())
    }

    pub(super) fn next(&self, size: u64) -> Option<Step> {
        let landed = self.landed_commits();
        let ahead = &self.stops[self.landed..];
        let within = ahead.partition_point(|stop| stop.commits_from_base - landed <= size);
        let chosen = within.saturating_sub(1);
        ahead.get(chosen).map(|stop| Step {
            target: stop.id,
            commits: stop.commits_from_base - landed,
            smallest: chosen == 0,
            last: chosen + 1 == ahead.len(),
        })
    }

    pub(super) fn advance_to(&mut self, target: ObjectId) {
        if let Some(offset) = self.stops[self.landed..]
            .iter()
            .position(|stop| stop.id == target)
        {
            self.landed += offset + 1;
        }
    }
}
