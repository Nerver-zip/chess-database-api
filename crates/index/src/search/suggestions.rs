//! Bounded name suggestions using the existing catalog B-tree ranges.

use super::control::SearchControl;
use super::metadata::normalize_name_search;
use super::query::QueryError;
use rusqlite::{named_params, Connection, OptionalExtension, Rows, Statement, ToSql};
use serde::Serialize;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

const MAX_IDENTITIES: usize = 256;
const MAX_NAME_ROWS: usize = 1024;
const MAX_PREFIX_SEEKS: usize = 4096;
const MAX_KEY_CHARS: usize = 256;
const EVENT_FILTERS: &str = "AND (:year IS NULL OR e.year = :year)
    AND (:site IS NULL OR e.normalized_site = :site)
    AND ((:date_lower IS NULL AND :date_upper IS NULL) OR EXISTS (
        SELECT 1 FROM games AS g WHERE g.event_id = e.event_id
        AND g.date_upper >= COALESCE(:date_lower, 0)
        AND g.date_lower <= COALESCE(:date_upper, 100000000)
    ))";

#[derive(Clone, Copy)]
pub enum SuggestionSource<'a> {
    Players,
    Events(EventSuggestionFilters<'a>),
}

#[derive(Clone, Copy, Default)]
pub struct EventSuggestionFilters<'a> {
    pub year: Option<u16>,
    pub site: Option<&'a str>,
    pub date_lower: Option<u32>,
    pub date_upper: Option<u32>,
}

/// Catalog prerequisites for each independent suggestion route.
pub fn availability(connection: &Connection) -> rusqlite::Result<(bool, bool)> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index'
                        AND name='player_names_exact' AND tbl_name='player_names'),
                EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index'
                        AND name='events_name' AND tbl_name='events')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchType {
    Exact,
    FoldedExact,
    Prefix,
    Fuzzy,
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct MatchEvidence {
    pub match_type: MatchType,
    pub edit_distance: u8,
    #[serde(skip)]
    comparison_name: String,
    pub matched_name: String,
}

pub struct Suggestions {
    pub candidate_truncated: bool,
    pub matches: Vec<(i64, MatchEvidence)>,
}

// Only suggestion ranking uses these folds. Catalog identity keys stay intact.
fn folded_chars(value: &str) -> impl Iterator<Item = char> + '_ {
    value.nfkd().filter_map(|character| {
        if is_combining_mark(character) {
            return None;
        }
        Some(match character {
            ',' | '，' => ' ',
            '‐' | '‑' | '‒' | '–' | '—' | '−' => '-',
            '‘' | '’' | 'ʼ' => '\'',
            other if other.is_whitespace() => ' ',
            other => other,
        })
    })
}

fn comparison_name(value: &str) -> String {
    folded_chars(value)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub struct SuggestionQuery {
    normalized: String,
    folded: Vec<char>,
    radius: u8,
}

impl SuggestionQuery {
    /// Normalization can expand characters. Reject empty and oversized comparison keys.
    pub fn parse(value: &str) -> Option<Self> {
        if value.chars().count() > 128
            || value.chars().any(|c| c.is_control() && !c.is_whitespace())
        {
            return None;
        }
        let normalized = normalize_name_search(value);
        let folded: Vec<_> = comparison_name(&normalized).chars().collect();
        let radius = match folded.len() {
            0 => return None,
            1..=2 => 0,
            3..=8 => 1,
            9..=MAX_KEY_CHARS => 2,
            _ => return None,
        };
        Some(Self {
            normalized,
            folded,
            radius,
        })
    }

    fn evidence(&self, key: &str, display_name: String) -> Option<MatchEvidence> {
        let comparison_name = comparison_name(key);
        let compared: Vec<_> = comparison_name.chars().collect();
        let (match_type, edit_distance) = if key == self.normalized {
            (MatchType::Exact, 0)
        } else if compared == self.folded {
            (MatchType::FoldedExact, 0)
        } else if compared.starts_with(&self.folded) {
            (MatchType::Prefix, 0)
        } else if self.radius != 0 {
            let mut state = Distance::new(self.folded.len());
            let mut best = u8::MAX;
            for character in compared {
                if character == ' ' {
                    best = best.min(state.score());
                }
                state.push(character, &self.folded);
                if state.minimum() > self.radius {
                    break;
                }
            }
            let best = best.min(state.score());
            if best > self.radius {
                return None;
            }
            (MatchType::Fuzzy, best)
        } else {
            return None;
        };
        Some(MatchEvidence {
            match_type,
            edit_distance,
            comparison_name,
            matched_name: display_name,
        })
    }
}

/// Restricted Damerau-Levenshtein state for a prefix. Retain two prior rows
/// to admit adjacent transpositions. The row minimum bounds any extension.
#[derive(Clone)]
struct Distance {
    previous: Vec<u8>,
    current: Vec<u8>,
    last: Option<char>,
}

impl Distance {
    fn new(length: usize) -> Self {
        Self {
            previous: vec![u8::MAX; length + 1],
            current: (0..=length).map(|n| n.min(255) as u8).collect(),
            last: None,
        }
    }

    fn push(&mut self, character: char, query: &[char]) {
        let mut next = vec![self.current[0].saturating_add(1); self.current.len()];
        for (i, wanted) in query.iter().enumerate() {
            let j = i + 1;
            let mut distance = next[j - 1]
                .min(self.current[j])
                .saturating_add(1)
                .min(self.current[j - 1].saturating_add(u8::from(character != *wanted)));
            if i > 0 && self.last == Some(*wanted) && character == query[i - 1] {
                distance = distance.min(self.previous[j - 2].saturating_add(1));
            }
            next[j] = distance;
        }
        self.previous = std::mem::replace(&mut self.current, next);
        self.last = Some(character);
    }

    fn score(&self) -> u8 {
        *self.current.last().expect("distance row")
    }

    fn minimum(&self) -> u8 {
        self.current.iter().copied().min().expect("distance row")
    }

    fn extend(&mut self, raw: &str, query: &SuggestionQuery) -> bool {
        for folded in folded_chars(raw) {
            if folded == ' ' {
                if self.score() <= query.radius {
                    return true;
                }
                if matches!(self.last, None | Some(' ')) {
                    continue;
                }
            }
            self.push(folded, &query.folded);
            if self.score() == 0 {
                return true;
            }
        }
        false
    }
}

fn prefix_end(prefix: &str) -> Option<String> {
    let mut prefix = prefix.to_owned();
    while let Some(last) = prefix.pop() {
        let next = if last == '\u{d7ff}' {
            0xe000
        } else {
            u32::from(last) + 1
        };
        if let Some(next) = char::from_u32(next) {
            prefix.push(next);
            return Some(prefix);
        }
    }
    None
}

struct Probe {
    prefix: String,
    next: String,
    end: Option<String>,
    depth: usize,
    distance: Distance,
    /// A completed comparison prefix permits collecting a whole B-tree range.
    collect: bool,
}

impl Probe {
    fn priority(&self) -> (Reverse<u8>, bool, usize, Reverse<&str>) {
        (
            Reverse(self.distance.minimum()),
            !self.collect,
            self.depth,
            Reverse(&self.next),
        )
    }
}

impl PartialEq for Probe {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Probe {}

impl PartialOrd for Probe {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Probe {
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority().cmp(&other.priority())
    }
}

struct Collector<'a> {
    query: &'a SuggestionQuery,
    control: &'a SearchControl,
    matches: BTreeMap<i64, MatchEvidence>,
    rows: usize,
    truncated: bool,
}

impl Collector<'_> {
    fn read(
        &mut self,
        statement: &mut Statement<'_>,
        source: SuggestionSource<'_>,
        lower: &str,
        upper: Option<&str>,
        skip_exact: bool,
    ) -> Result<(), QueryError> {
        let limit = (MAX_NAME_ROWS - self.rows + 1) as i64;
        // The initial exact lookup already considered every row with this key.
        let skip = skip_exact.then_some(self.query.normalized.as_str());
        let rows = match source {
            SuggestionSource::Players => statement.query(
                named_params! {":lower": lower, ":upper": upper, ":skip": skip, ":limit": limit},
            )?,
            SuggestionSource::Events(filters) => statement.query(named_params! {
                ":lower": lower, ":upper": upper, ":skip": skip, ":limit": limit,
                ":year": filters.year, ":site": filters.site,
                ":date_lower": filters.date_lower, ":date_upper": filters.date_upper,
            })?,
        };
        self.consume(rows)
    }

    fn consume(&mut self, mut rows: Rows<'_>) -> Result<(), QueryError> {
        while let Some(row) = rows.next()? {
            if self.rows == MAX_NAME_ROWS {
                self.truncated = true;
                break;
            }
            self.rows += 1;
            if self.control.expired() {
                return Err(QueryError::Deadline);
            }
            let id = row.get(0)?;
            let key: String = row.get(1)?;
            let Some(evidence) = self.query.evidence(&key, row.get(2)?) else {
                continue;
            };
            if let Some(current) = self.matches.get_mut(&id) {
                if evidence < *current {
                    *current = evidence;
                }
            } else if self.matches.len() == MAX_IDENTITIES {
                self.truncated = true;
                break;
            } else {
                self.matches.insert(id, evidence);
            }
        }
        Ok(())
    }

    fn finish(self, seeks: usize, limit: usize) -> Suggestions {
        let mut matches: Vec<_> = self.matches.into_iter().collect();
        tracing::debug!(
            seeks,
            name_rows = self.rows,
            identities = matches.len(),
            truncated = self.truncated,
            "Name suggestion work"
        );
        matches.sort_unstable_by(|(left_id, left), (right_id, right)| {
            left.cmp(right).then_with(|| left_id.cmp(right_id))
        });
        matches.truncate(limit);
        Suggestions {
            candidate_truncated: self.truncated,
            matches,
        }
    }
}

fn read_scoped_events(
    connection: &Connection,
    filters: EventSuggestionFilters<'_>,
    collector: &mut Collector<'_>,
) -> Result<bool, QueryError> {
    let (column, index, scope): (_, _, &dyn ToSql) = if let Some(site) = &filters.site {
        ("normalized_site", "events_site", site)
    } else if let Some(year) = &filters.year {
        ("year", "events_year", year)
    } else {
        return Ok(false);
    };
    let indexed: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'events' AND name = ?1)",
        [index],
        |row| row.get(0),
    )?;
    if !indexed {
        return Ok(false);
    }
    let from = format!("FROM events AS e INDEXED BY {index} WHERE e.{column} = :scope");
    // Enumerate a complete narrow scope. Broad scopes still use the name tree.
    let too_broad: bool = connection.query_row(
        &format!("SELECT EXISTS(SELECT 1 {from} LIMIT 1 OFFSET :max_identities)"),
        named_params! {":scope": scope, ":max_identities": MAX_IDENTITIES as i64},
        |row| row.get(0),
    )?;
    if too_broad {
        return Ok(false);
    }
    let mut statement = connection.prepare(&format!(
        "SELECT e.event_id, e.normalized_name, e.display_name {from} {EVENT_FILTERS}"
    ))?;
    collector.consume(statement.query(named_params! {
        ":scope": scope, ":year": filters.year, ":site": filters.site,
        ":date_lower": filters.date_lower, ":date_upper": filters.date_upper,
    })?)?;
    Ok(true)
}

pub fn suggestions(
    connection: &Connection,
    source: SuggestionSource<'_>,
    query: &SuggestionQuery,
    limit: usize,
    control: &SearchControl,
) -> Result<Suggestions, QueryError> {
    if control.expired() {
        return Err(QueryError::Deadline);
    }
    control.interrupt_sqlite(connection);
    let mut collector = Collector {
        query,
        control,
        matches: BTreeMap::new(),
        rows: 0,
        truncated: false,
    };
    if let SuggestionSource::Events(filters) = source {
        if read_scoped_events(connection, filters, &mut collector)? {
            return Ok(collector.finish(0, limit));
        }
    }
    let (table, id, index, ordering, filters) = match source {
        SuggestionSource::Players => (
            "player_names",
            "player_id",
            "player_names_exact",
            "e.normalized_name, e.player_id, e.display_name",
            "",
        ),
        SuggestionSource::Events(_) => (
            "events",
            "event_id",
            "events_name",
            "e.normalized_name, e.year, e.normalized_site, e.event_id",
            EVENT_FILTERS,
        ),
    };
    let from = format!("FROM {table} AS e INDEXED BY {index}");
    let columns = format!("SELECT e.{id}, e.normalized_name, e.display_name {from}");
    let mut seek = connection.prepare(&format!(
        "SELECT normalized_name {from} WHERE normalized_name >= ?1 ORDER BY normalized_name LIMIT 1"
    ))?;
    let mut last_in_range = connection.prepare(&format!(
        "SELECT normalized_name {from} WHERE normalized_name >= ?1 AND normalized_name < ?2
         ORDER BY normalized_name DESC LIMIT 1"
    ))?;
    let mut exact = connection.prepare(&format!(
        "{columns} WHERE e.normalized_name = :lower AND :upper IS NULL
         AND :skip IS NULL {filters} ORDER BY {ordering} LIMIT :limit"
    ))?;
    // Keep the range bound sargable. Some names with a maximal Unicode prefix have no upper bound.
    let range_sql = |bound: &str| {
        format!(
            "{columns} WHERE e.normalized_name >= :lower AND {bound}
         AND e.normalized_name != :skip {filters}
         ORDER BY {ordering} LIMIT :limit"
        )
    };
    let mut range = connection.prepare(&range_sql("e.normalized_name < :upper"))?;
    let mut unbounded = connection.prepare(&range_sql(":upper IS NULL"))?;
    collector.read(&mut exact, source, &query.normalized, None, false)?;
    let mut pending = BinaryHeap::from([Probe {
        prefix: String::new(),
        next: String::new(),
        end: None,
        depth: 0,
        distance: Distance::new(query.folded.len()),
        collect: false,
    }]);
    let mut seeks = 0;
    while let Some(mut probe) = pending.pop() {
        if collector.truncated || seeks == MAX_PREFIX_SEEKS {
            collector.truncated = true;
            break;
        }
        if control.expired() {
            return Err(QueryError::Deadline);
        }
        if probe.collect {
            let statement = if probe.end.is_some() {
                &mut range
            } else {
                &mut unbounded
            };
            collector.read(statement, source, &probe.prefix, probe.end.as_deref(), true)?;
            continue;
        }
        seeks += 1;
        let Some(first): Option<String> =
            seek.query_row([&probe.next], |row| row.get(0)).optional()?
        else {
            continue;
        };
        if !first.starts_with(&probe.prefix) {
            continue;
        }
        let Some(character) = first[probe.prefix.len()..].chars().next() else {
            if probe.prefix != query.normalized && probe.distance.score() <= query.radius {
                collector.read(&mut exact, source, &probe.prefix, None, false)?;
            }
            probe.next.push('\0');
            pending.push(probe);
            continue;
        };
        let mut child = probe.prefix.clone();
        child.push(character);
        let end = prefix_end(&child);
        let mut depth = probe.depth + 1;
        let mut distance = probe.distance.clone();
        let mut collect = distance.extend(&child[probe.prefix.len()..], query);
        if !collect && distance.minimum() <= query.radius && depth >= 2 && first.len() > child.len()
        {
            if let Some(end) = end.as_deref().filter(|_| seeks < MAX_PREFIX_SEEKS) {
                // Every key between the first and last key shares their common
                // prefix. Consume it in one step through thin index ranges.
                seeks += 1;
                let last: String =
                    last_in_range.query_row([child.as_str(), end], |row| row.get(0))?;
                let suffix = &first[child.len()..];
                let shared_bytes = suffix
                    .chars()
                    .zip(last[child.len()..].chars())
                    .take(MAX_KEY_CHARS.saturating_sub(depth))
                    .take_while(|(left, right)| left == right)
                    .map(|(character, _)| character.len_utf8())
                    .sum::<usize>();
                let shared = &suffix[..shared_bytes];
                collect = distance.extend(shared, query);
                child.push_str(shared);
                depth += shared.chars().count();
            }
        }
        if collect || distance.minimum() <= query.radius {
            if depth <= MAX_KEY_CHARS {
                pending.push(Probe {
                    next: child.clone(),
                    end: prefix_end(&child),
                    prefix: child,
                    depth,
                    distance,
                    collect,
                });
            } else {
                collector.truncated = true;
            }
        }
        if let Some(next) = end.filter(|next| probe.end.as_ref().is_none_or(|end| next < end)) {
            probe.next = next;
            pending.push(probe);
        }
    }
    Ok(collector.finish(seeks, limit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::time::Duration;

    fn reference_fold(key: &str) -> String {
        let decomposed: String = key.nfkd().filter(|c| !is_combining_mark(*c)).collect();
        decomposed
            .replace([',', '，'], " ")
            .replace(['‐', '‑', '‒', '–', '—', '−'], "-")
            .replace(['‘', '’', 'ʼ'], "'")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    // Full optimal-string-alignment matrix over two complete strings.
    fn reference_distance(left: &str, right: &str) -> usize {
        let left = left.chars().collect::<Vec<_>>();
        let right = right.chars().collect::<Vec<_>>();
        let mut matrix = vec![vec![0; right.len() + 1]; left.len() + 1];
        for (row, distances) in matrix.iter_mut().enumerate() {
            distances[0] = row;
        }
        for (column, distance) in matrix[0].iter_mut().enumerate() {
            *distance = column;
        }
        for (i, a) in left.iter().enumerate() {
            for (j, b) in right.iter().enumerate() {
                let mut score = (matrix[i][j + 1] + 1)
                    .min(matrix[i + 1][j] + 1)
                    .min(matrix[i][j] + usize::from(a != b));
                if i > 0 && j > 0 && *a == right[j - 1] && left[i - 1] == *b {
                    score = score.min(matrix[i - 1][j - 1] + 1);
                }
                matrix[i + 1][j + 1] = score;
            }
        }
        matrix[left.len()][right.len()]
    }

    fn reference_rank(query: &str, names: &[(i64, &str)]) -> Vec<(i64, MatchEvidence)> {
        // Reuse the persisted catalog key contract. Matching and ranking below
        // never call the indexed implementation or its incremental distance.
        let exact_key = normalize_name_search(query);
        let query = reference_fold(&exact_key);
        let radius = match query.chars().count() {
            1..=2 => 0,
            3..=8 => 1,
            _ => 2,
        };
        let mut best = BTreeMap::new();
        for &(id, name) in names {
            let key = normalize_name_search(name);
            let folded = reference_fold(&key);
            let (class, distance) = if exact_key == key {
                (MatchType::Exact, 0)
            } else if query == folded {
                (MatchType::FoldedExact, 0)
            } else if folded.starts_with(&query) {
                (MatchType::Prefix, 0)
            } else {
                let distance = folded
                    .match_indices(' ')
                    .map(|(end, _)| &folded[..end])
                    .chain([folded.as_str()])
                    .map(|prefix| reference_distance(&query, prefix))
                    .min()
                    .unwrap();
                if distance > radius {
                    continue;
                }
                (MatchType::Fuzzy, distance as u8)
            };
            let rank = (class, distance, folded, name);
            let existing = best.entry(id).or_insert_with(|| rank.clone());
            if rank < *existing {
                *existing = rank;
            }
        }
        let mut matches = best.into_iter().collect::<Vec<_>>();
        matches.sort_by(|(a_id, a), (b_id, b)| a.cmp(b).then_with(|| a_id.cmp(b_id)));
        matches
            .into_iter()
            .map(|(id, (match_type, edit_distance, comparison_name, name))| {
                (
                    id,
                    MatchEvidence {
                        match_type,
                        edit_distance,
                        comparison_name,
                        matched_name: name.into(),
                    },
                )
            })
            .collect()
    }

    #[test]
    fn indexed_search_matches_exhaustive_ranking_for_players_and_events() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE player_names(player_id INTEGER, display_name TEXT, normalized_name TEXT);
             CREATE INDEX player_names_exact ON player_names(normalized_name, player_id, display_name);
             CREATE TABLE events(event_id INTEGER PRIMARY KEY, display_name TEXT, normalized_name TEXT,
                                 year INTEGER, normalized_site TEXT);
             CREATE INDEX events_name ON events(normalized_name, year, normalized_site, event_id);
             CREATE INDEX events_year ON events(year, event_id);
             CREATE INDEX events_site ON events(normalized_site, event_id);
             CREATE TABLE games(event_id INTEGER, date_lower INTEGER, date_upper INTEGER);"
        ).unwrap();
        let players = [
            (1, "María de la Cruz"),
            (1, "Ｍaría,  de la Cruz"),
            (2, "María de la Cruz"),
            (3, "Maria de la Crux"),
            (4, "Marie de la Cruz"),
            (5, "María de la Cruz Jr."),
            (6, "van der Meer"),
            (7, "O’Neill–Wong"),
            (8, "O'Neill Wong"),
            (9, "ﬂora"),
            (10, "里奈 木村"),
            (11, ",, Flora"),
            (12, "A. Floran"),
            (13, "Flora,"),
            (14, "ﬂoran"),
        ];
        for (id, display) in players {
            connection
                .execute(
                    "INSERT INTO player_names VALUES (?1, ?2, ?3)",
                    params![id, display, normalize_name_search(display)],
                )
                .unwrap();
        }
        let events = [
            (1, "Spring Open", 2024, "oslo"),
            (2, "Spring Open", 2025, "oslo"),
            (3, "Spring Open", 2025, "rome"),
            (4, "Spring, Open Finals", 2025, "oslo"),
            (5, "Sprüng Open", 2025, "oslo"),
            (6, "Ｗorld Cup", 2024, "rome"),
        ];
        for (id, display, year, site) in events {
            connection
                .execute(
                    "INSERT INTO events VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![id, display, normalize_name_search(display), year, site],
                )
                .unwrap();
        }
        let compare = |source, names: &[(i64, &str)], raw: &str| {
            let query = SuggestionQuery::parse(raw).unwrap();
            let expected = reference_rank(raw, names);
            let actual = suggestions(
                &connection,
                source,
                &query,
                names.len(),
                &SearchControl::new(Duration::from_secs(5)),
            )
            .unwrap();
            assert!(!actual.candidate_truncated, "{raw}");
            assert_eq!(actual.matches, expected, "{raw}");
        };
        for raw in [
            "Maria de la Cruz",
            "  Ｍaría,\tde la Cruz ",
            "Maria de la Crruz",
            "Maria de la Cuz",
            "Maria de la Cruf",
            "Maria de la Curz",
            "Zaria de la Cruz",
            "aria de la Cruz",
            "xMaria de la Cruz",
            "Maria de la Cr",
            "Maria de la Cur",
            "van der Mere",
            "van der",
            "Ｏ’Neill—Wong",
            "O'Neill-Won",
            "Flora",
            "Fl",
            "Frola",
            "ﬂora ",
            ",Floa",
            "里奈 木柎",
            "里奈",
            "unrelated name",
        ] {
            compare(SuggestionSource::Players, &players, raw);
        }
        for (year, site) in [(None, None), (Some(2025), None), (Some(2025), Some("oslo"))] {
            let filters = EventSuggestionFilters {
                year,
                site,
                ..Default::default()
            };
            let names = events
                .iter()
                .filter(|(_, _, y, s)| {
                    year.is_none_or(|year| year == *y) && site.is_none_or(|site| site == *s)
                })
                .map(|(id, name, _, _)| (*id, *name))
                .collect::<Vec<_>>();
            for raw in [
                "Spring Open",
                "Xpring Open",
                "Sprnig Open",
                "Spring",
                "Sprign",
                "Spring Ope",
                "Spring, Open",
                "Sprung Open",
                "Ｗorld Cup",
                "nonexistent cup",
            ] {
                compare(SuggestionSource::Events(filters), &names, raw);
            }
        }
    }

    #[test]
    fn exact_rows_only_count_once_toward_the_candidate_budget() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE player_names(player_id INTEGER, display_name TEXT, normalized_name TEXT);
             CREATE INDEX player_names_exact ON player_names(normalized_name, player_id, display_name);"
        ).unwrap();
        for alias in 0..MAX_NAME_ROWS - 1 {
            connection
                .execute(
                    "INSERT INTO player_names VALUES (1, ?1, 'same name')",
                    [format!("Alias {alias}")],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO player_names VALUES (2, 'Same Name Jr.', 'same name jr.')",
                [],
            )
            .unwrap();
        let query = SuggestionQuery::parse("Same Name").unwrap();
        let run = || {
            suggestions(
                &connection,
                SuggestionSource::Players,
                &query,
                10,
                &SearchControl::new(Duration::from_secs(5)),
            )
            .unwrap()
        };
        let complete = run();
        assert!(!complete.candidate_truncated);
        assert_eq!(
            complete
                .matches
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
            [1, 2]
        );

        connection
            .execute(
                "INSERT INTO player_names VALUES (3, 'Same Name Sr.', 'same name sr.')",
                [],
            )
            .unwrap();
        let limited = run();
        assert!(limited.candidate_truncated);
        assert_eq!(limited.matches, complete.matches);
    }

    #[test]
    fn folded_evidence_retains_aliases_and_distinct_identities() {
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE player_names (
                player_id INTEGER NOT NULL, display_name TEXT NOT NULL, normalized_name TEXT NOT NULL,
                PRIMARY KEY(player_id, display_name)
             ) WITHOUT ROWID;
             CREATE INDEX player_names_exact ON player_names(normalized_name, player_id);
             CREATE TABLE events (event_id INTEGER PRIMARY KEY, display_name TEXT,
                normalized_name TEXT, year INTEGER, normalized_site TEXT);
             CREATE INDEX events_name ON events(normalized_name, year, normalized_site, event_id);
             CREATE INDEX events_year ON events(year, event_id);
             CREATE INDEX events_site ON events(normalized_site, event_id);
             CREATE TABLE games (event_id INTEGER, date_lower INTEGER, date_upper INTEGER);
             INSERT INTO events VALUES
               (1, 'Spring Open', 'spring open', 2024, 'oslo'),
               (2, 'Spring Open', 'spring open', 2025, 'oslo'),
               (3, 'Spring Open', 'spring open', 2025, 'rome');
             INSERT INTO games VALUES (1, 20240201, 20240229), (2, 20250501, 20250531);",
        ).unwrap();
        assert_eq!(availability(&connection).unwrap(), (true, true));
        for (id, name) in [
            (1, "Élaine,  D’Arcy"),
            (1, "Ｅlaine D'Arcy"),
            (2, "Élaine,  D’Arcy"),
            (3, "Elaine D'Arcy Jr."),
            (4, "Elaine D'Arci"),
        ] {
            connection
                .execute(
                    "INSERT INTO player_names VALUES (?1, ?2, ?3)",
                    params![id, name, normalize_name_search(name)],
                )
                .unwrap();
        }
        let control = SearchControl::new(Duration::from_secs(5));
        let query = SuggestionQuery::parse(" ＥLAINE   D'Arcy ").unwrap();
        let result =
            suggestions(&connection, SuggestionSource::Players, &query, 20, &control).unwrap();
        assert!(!result.candidate_truncated);
        let ranked: Vec<_> = result
            .matches
            .iter()
            .map(|(id, evidence)| (*id, evidence.match_type))
            .collect();
        assert_eq!(
            ranked,
            [
                (1, MatchType::Exact),
                (2, MatchType::FoldedExact),
                (3, MatchType::Prefix),
                (4, MatchType::Fuzzy)
            ]
        );
        assert_eq!(result.matches[0].1.matched_name, "Ｅlaine D'Arcy");
        assert_eq!(result.matches[1].1.matched_name, "Élaine,  D’Arcy");
        assert_eq!(result.matches[3].1.edit_distance, 1);

        let query = SuggestionQuery::parse("Sprnig Open").unwrap();
        let all = suggestions(
            &connection,
            SuggestionSource::Events(EventSuggestionFilters::default()),
            &query,
            20,
            &control,
        )
        .unwrap();
        assert_eq!(
            all.matches.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        let filters = EventSuggestionFilters {
            year: Some(2025),
            site: Some("oslo"),
            date_lower: Some(20250516),
            date_upper: Some(20250516),
        };
        let source = SuggestionSource::Events(filters);
        let scoped = suggestions(&connection, source, &query, 20, &control).unwrap();
        assert_eq!(
            scoped.matches.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [2]
        );
        assert!(!scoped.candidate_truncated);
        connection
            .execute_batch(
                "WITH RECURSIVE seq(n) AS (VALUES (10) UNION ALL SELECT n + 1 FROM seq WHERE n < 266)
                 INSERT INTO events SELECT n, 'Other', 'other', 2025, 'oslo' FROM seq;",
            )
            .unwrap();
        let broad_scope = suggestions(&connection, source, &query, 20, &control).unwrap();
        assert_eq!(broad_scope.matches, scoped.matches);
        connection.execute("DROP INDEX events_site", []).unwrap();
        let legacy_scope = suggestions(&connection, source, &query, 20, &control).unwrap();
        assert_eq!(legacy_scope.matches, scoped.matches);

        let short = SuggestionQuery::parse("Bi").unwrap();
        assert!(
            suggestions(&connection, SuggestionSource::Players, &short, 10, &control)
                .unwrap()
                .matches
                .is_empty()
        );
        assert!(SuggestionQuery::parse(&"a".repeat(129)).is_none());
        control.cancel();
        assert!(matches!(
            suggestions(&connection, SuggestionSource::Players, &short, 10, &control),
            Err(QueryError::Deadline)
        ));
        connection.progress_handler(0, None::<fn() -> bool>);
        connection.execute("DROP INDEX events_name", []).unwrap();
        assert_eq!(availability(&connection).unwrap(), (true, false));
    }

    #[test]
    fn candidate_limit_preserves_homonyms_and_signals_truncation() {
        let mut connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE player_names (
                player_id INTEGER NOT NULL, display_name TEXT NOT NULL, normalized_name TEXT NOT NULL,
                PRIMARY KEY(player_id, display_name)
             ) WITHOUT ROWID;
             CREATE INDEX player_names_exact ON player_names(normalized_name, player_id);",
        ).unwrap();
        let transaction = connection.transaction().unwrap();
        for id in 1..=300 {
            transaction
                .execute(
                    "INSERT INTO player_names VALUES (?1, 'Same Name', 'same name')",
                    [id],
                )
                .unwrap();
        }
        transaction.commit().unwrap();
        let result = suggestions(
            &connection,
            SuggestionSource::Players,
            &SuggestionQuery::parse("Same Name").unwrap(),
            20,
            &SearchControl::new(Duration::from_secs(5)),
        )
        .unwrap();
        assert!(result.candidate_truncated);
        assert_eq!(
            result.matches.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            (1..=20).collect::<Vec<_>>()
        );
    }
}
