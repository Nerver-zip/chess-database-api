//! Queries over the derived metadata and occurrence indexes.

use super::control::SearchControl;
use super::metadata::TimeControlSpeed;
use super::postings::{PostingIter, SearchPosting, SearchPostingsReader};
use crate::position::IndexError;
use chess_database_core::{CompactMove, GameResult, GameSourceAttribution, PositionKey};
use rusqlite::{params_from_iter, types::Value, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

const SUMMARY_COLUMNS: &str =
    "game_id, white_name, black_name, white_rating, black_rating, result, date_original,
     event_name, site_name, round_name, eco, time_control, time_control_category, plies,
     starting_fen, source_id, broadcast_url, white_player_id, black_player_id, event_id,
     white_fide_id, black_fide_id";

pub(super) const SMALL_POSITION_THRESHOLD: usize = 512;
pub(super) const MAX_POSITION_WORK: usize = 250_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GameSort {
    #[default]
    #[serde(rename = "default")]
    Ordinal,
    DateAsc,
    DateDesc,
    WhiteRating,
    BlackRating,
    AverageRating,
    GameLength,
}

impl GameSort {
    fn expression(self) -> &'static str {
        match self {
            Self::Ordinal => "ordinal",
            Self::DateAsc => "coalesce(date_lower,100000000)",
            Self::DateDesc => "coalesce(date_lower,-1)",
            Self::WhiteRating => "coalesce(white_rating,-1)",
            Self::BlackRating => "coalesce(black_rating,-1)",
            Self::AverageRating => "coalesce(average_rating_sum,-1)",
            Self::GameLength => "plies",
        }
    }

    fn ascending(self) -> bool {
        matches!(self, Self::Ordinal | Self::DateAsc)
    }

    fn comparator(self) -> &'static str {
        if self.ascending() {
            ">"
        } else {
            "<"
        }
    }

    fn order(self) -> String {
        let direction = if self.ascending() { "ASC" } else { "DESC" };
        format!("{} {direction}, ordinal {direction}", self.expression())
    }

    fn compare(self, left: PageKey, right: PageKey) -> std::cmp::Ordering {
        let order = (left.value, left.ordinal).cmp(&(right.value, right.ordinal));
        if self.ascending() {
            order
        } else {
            order.reverse()
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlayerSide {
    #[default]
    Either,
    White,
    Black,
}

#[derive(Clone, Debug, Serialize)]
pub enum PlayerSelector {
    Name(String),
    Id(u64),
    Ids(Vec<u64>),
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct EcoCode([u8; 3]);

impl EcoCode {
    pub fn parse(value: &str) -> Option<Self> {
        let [family, tens, ones]: [u8; 3] = value.as_bytes().try_into().ok()?;
        let family = family.to_ascii_uppercase();
        (matches!(family, b'A'..=b'E') && tens.is_ascii_digit() && ones.is_ascii_digit())
            .then_some(Self([family, tens, ones]))
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("validated ASCII ECO code")
    }

    pub(super) fn slot(self) -> usize {
        usize::from(self.0[0] - b'A') * 100
            + usize::from(self.0[1] - b'0') * 10
            + usize::from(self.0[2] - b'0')
    }

    pub(super) fn from_slot(slot: usize) -> Self {
        debug_assert!(slot < 500);
        Self([
            b'A' + (slot / 100) as u8,
            b'0' + (slot / 10 % 10) as u8,
            b'0' + (slot % 10) as u8,
        ])
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Range {
    pub min: Option<u32>,
    pub max: Option<u32>,
}

impl Range {
    fn constrain(self, predicates: &mut Predicates, column: &str, multiplier: u32) {
        if let Some(min) = self.min {
            predicates.add(
                format!("{column} >= ?"),
                i64::from(min) * i64::from(multiplier),
            );
        }
        if let Some(max) = self.max {
            predicates.add(
                format!("{column} <= ?"),
                i64::from(max) * i64::from(multiplier),
            );
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct GameFilters {
    pub player: Option<PlayerSelector>,
    pub player_side: PlayerSide,
    pub opponent: Option<PlayerSelector>,
    pub white: Option<PlayerSelector>,
    pub black: Option<PlayerSelector>,
    pub white_rating: Range,
    pub black_rating: Range,
    pub player_rating: Range,
    pub both_ratings: Range,
    pub either_rating: Range,
    pub average_rating: Range,
    pub year: Range,
    pub date: Range,
    pub result: Option<String>,
    pub event_id: Option<u64>,
    pub event: Option<String>,
    pub site: Option<String>,
    pub eco: Option<String>,
    pub time_control_category: Option<String>,
    pub plies: Range,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub event_ids_any: Vec<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub eco_any: Vec<EcoCode>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub result_any: Vec<GameResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub time_control_category_any: Vec<TimeControlSpeed>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct PositionFilter {
    pub key: PositionKey,
    pub continuation: Option<CompactMove>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct PositionMatch {
    pub ply: u16,
    pub continuation: Option<CompactMove>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageKey {
    pub value: i64,
    pub ordinal: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct GameSummary {
    pub id: String,
    pub white: String,
    pub black: String,
    pub white_rating: Option<u16>,
    pub black_rating: Option<u16>,
    pub result: String,
    pub date: Option<String>,
    pub event: Option<String>,
    pub site: Option<String>,
    pub round: Option<String>,
    pub eco: Option<String>,
    pub time_control: Option<String>,
    pub time_control_category: String,
    pub plies: u16,
    pub starting_fen: Option<String>,
    pub source_id: Option<String>,
    pub broadcast_url: Option<String>,
    pub white_player_id: String,
    pub black_player_id: String,
    pub event_id: Option<String>,
    pub white_fide_id: Option<String>,
    pub black_fide_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_match: Option<GamePositionMatch>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GamePositionMatch {
    pub ply: u16,
    pub continuation: Option<String>,
}

#[derive(Debug)]
pub struct GamePage {
    pub games: Vec<GameSummary>,
    pub after: Option<PageKey>,
    pub total: Option<u64>,
}

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("Metadata catalog: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Position postings: {0}")]
    Index(#[from] IndexError),
    #[error("Stored source attribution is invalid")]
    Attribution(#[from] serde_json::Error),
    #[error("Query work limit exceeded")]
    WorkLimit,
    #[error("Query deadline exceeded")]
    Deadline,
}

#[derive(Default)]
struct Predicates {
    sql: Vec<String>,
    values: Vec<Value>,
}

impl Predicates {
    fn add(&mut self, sql: impl Into<String>, value: impl Into<Value>) {
        self.sql.push(sql.into());
        self.values.push(value.into());
    }

    fn include(&mut self, predicates: Self) {
        self.sql.extend(predicates.sql);
        self.values.extend(predicates.values);
    }

    fn any<V: Into<Value>>(&mut self, column: &str, values: impl ExactSizeIterator<Item = V>) {
        if values.len() != 0 {
            let markers = vec!["?"; values.len()].join(", ");
            self.sql.push(format!("{column} IN ({markers})"));
            self.values.extend(values.map(Into::into));
        }
    }

    fn and(mut self, other: Self) -> Self {
        self.include(other);
        self
    }

    fn or(mut self, other: Self) -> Self {
        let sql = format!(
            "(({}) OR ({}))",
            self.sql.join(" AND "),
            other.sql.join(" AND ")
        );
        self.values.extend(other.values);
        self.sql = vec![sql];
        self
    }

    fn clause(&self) -> String {
        if self.sql.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", self.sql.join(" AND "))
        }
    }
}

fn player_predicate(selector: &PlayerSelector, side: &'static str, out: &mut Predicates) {
    match selector {
        PlayerSelector::Name(name) => out.add(format!("{side}_name_norm = ?"), name.clone()),
        PlayerSelector::Id(id) => out.add(format!("{side}_player_id = ?"), *id as i64),
        PlayerSelector::Ids(ids) => out.any(
            &format!("{side}_player_id"),
            ids.iter().map(|id| *id as i64),
        ),
    }
}

pub struct SearchCondition {
    pub sql: String,
    pub values: Vec<Value>,
}

impl GameFilters {
    pub fn condition(&self) -> SearchCondition {
        let predicates = self.predicates(GameSort::Ordinal);
        SearchCondition {
            sql: if predicates.sql.is_empty() {
                "1".into()
            } else {
                predicates.sql.join(" AND ")
            },
            values: predicates.values,
        }
    }

    fn match_player_side(
        &self,
        player: &PlayerSelector,
        side: &'static str,
        other: &'static str,
    ) -> Predicates {
        let mut predicates = Predicates::default();
        player_predicate(player, side, &mut predicates);
        if let Some(opponent) = &self.opponent {
            player_predicate(opponent, other, &mut predicates);
        }
        self.player_rating
            .constrain(&mut predicates, &format!("{side}_rating"), 1);
        predicates
    }

    /// Color bitmask for the primary player's existing filter orientations.
    pub(super) fn perspective_expression(&self, player: &PlayerSelector) -> SearchCondition {
        let white = self.match_player_side(player, "white", "black");
        let black = self.match_player_side(player, "black", "white");
        SearchCondition {
            sql: format!(
                "(CASE WHEN {} THEN 1 ELSE 0 END + CASE WHEN {} THEN 2 ELSE 0 END)",
                white.sql.join(" AND "),
                black.sql.join(" AND "),
            ),
            values: white.values.into_iter().chain(black.values).collect(),
        }
    }

    fn predicates(&self, sort: GameSort) -> Predicates {
        let mut out = Predicates::default();
        if let Some(player) = &self.player {
            let match_side = |side, other| self.match_player_side(player, side, other);
            let selected = match self.player_side {
                PlayerSide::White => match_side("white", "black"),
                PlayerSide::Black => match_side("black", "white"),
                PlayerSide::Either => match_side("white", "black").or(match_side("black", "white")),
            };
            out.include(selected);
        }
        if let Some(white) = &self.white {
            player_predicate(white, "white", &mut out);
        }
        if let Some(black) = &self.black {
            player_predicate(black, "black", &mut out);
        }
        self.white_rating.constrain(&mut out, "white_rating", 1);
        self.black_rating.constrain(&mut out, "black_rating", 1);
        self.both_ratings.constrain(&mut out, "white_rating", 1);
        self.both_ratings.constrain(&mut out, "black_rating", 1);
        if self.either_rating != Range::default() {
            let mut white = Predicates::default();
            let mut black = Predicates::default();
            self.either_rating.constrain(&mut white, "white_rating", 1);
            self.either_rating.constrain(&mut black, "black_rating", 1);
            out.include(white.or(black));
        }
        self.average_rating
            .constrain(&mut out, "average_rating_sum", 2);
        if self.year != Range::default() && matches!(sort, GameSort::DateAsc | GameSort::DateDesc) {
            // The catalog derives year from date_lower. Bounds in the sort expression
            // let SQLite seek the date-order index before reading the first page.
            out.sql.push("date_lower IS NOT NULL".into());
            let date_sort = sort.expression();
            if let Some(min) = self.year.min {
                out.add(format!("{date_sort} >= ?"), i64::from(min) * 10_000 + 101);
            }
            if let Some(max) = self.year.max {
                out.add(format!("{date_sort} <= ?"), i64::from(max) * 10_000 + 1231);
            }
        } else {
            self.year.constrain(&mut out, "year", 1);
        }
        self.plies.constrain(&mut out, "plies", 1);
        if let Some(min) = self.date.min {
            out.add("date_upper >= ?", i64::from(min));
        }
        if let Some(max) = self.date.max {
            out.add("date_lower <= ?", i64::from(max));
        }
        if let Some(id) = self.event_id {
            out.add("event_id = ?", id as i64);
        }
        for (value, sql) in [
            (&self.result, "result = ?"),
            (&self.event, "event_norm = ?"),
            (&self.site, "site_norm = ?"),
            (&self.eco, "eco = ?"),
            (&self.time_control_category, "time_control_category = ?"),
        ] {
            if let Some(value) = value {
                out.add(sql, value.clone());
            }
        }
        out.any("event_id", self.event_ids_any.iter().map(|id| *id as i64));
        out.any(
            "eco",
            self.eco_any.iter().map(|eco| eco.as_str().to_owned()),
        );
        out.any(
            "result",
            self.result_any
                .iter()
                .map(|result| result.to_str().to_owned()),
        );
        out.any(
            "time_control_category",
            self.time_control_category_any
                .iter()
                .map(|speed| speed.as_str().to_owned()),
        );
        out
    }
}

fn map_summary(row: &Row<'_>, start: usize) -> rusqlite::Result<GameSummary> {
    let id: [u8; 8] = row.get(start)?;
    let col = |offset| start + offset;
    Ok(GameSummary {
        id: u64::from_be_bytes(id).to_string(),
        white: row.get(col(1))?,
        black: row.get(col(2))?,
        white_rating: row.get(col(3))?,
        black_rating: row.get(col(4))?,
        result: row.get(col(5))?,
        date: row.get(col(6))?,
        event: row.get(col(7))?,
        site: row.get(col(8))?,
        round: row.get(col(9))?,
        eco: row.get(col(10))?,
        time_control: row.get(col(11))?,
        time_control_category: row.get(col(12))?,
        plies: row.get(col(13))?,
        starting_fen: row.get(col(14))?,
        source_id: row.get(col(15))?,
        broadcast_url: row.get(col(16))?,
        white_player_id: row.get::<_, u64>(col(17))?.to_string(),
        black_player_id: row.get::<_, u64>(col(18))?.to_string(),
        event_id: row.get::<_, Option<u64>>(col(19))?.map(|id| id.to_string()),
        white_fide_id: row.get(col(20))?,
        black_fide_id: row.get(col(21))?,
        position_match: None,
    })
}

pub fn game_metadata(connection: &Connection, id: u64) -> Result<Option<GameSummary>, QueryError> {
    Ok(connection
        .query_row(
            &format!("SELECT {SUMMARY_COLUMNS} FROM games WHERE game_id = ?"),
            [id.to_be_bytes()],
            |row| map_summary(row, 0),
        )
        .optional()?)
}

pub fn source_attributions(
    connection: &Connection,
    id: u64,
) -> Result<Vec<GameSourceAttribution>, QueryError> {
    let row = connection
        .query_row(
            "SELECT attributions_json FROM source_attributions WHERE game_id = ?",
            [id.to_be_bytes()],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    match row {
        Some(json) => Ok(serde_json::from_str(&json)?),
        None => Ok(Vec::new()),
    }
}

pub(super) fn matching_posting(
    postings: &SearchPostingsReader,
    position: PositionFilter,
    ordinal: u32,
    control: &SearchControl,
) -> Result<Option<SearchPosting>, QueryError> {
    let Some(mut group) = postings.seek(position.key, ordinal)? else {
        return Ok(None);
    };
    for posting in &mut group {
        if control.expired() {
            return Err(QueryError::Deadline);
        }
        let posting = posting?;
        if posting.ordinal > ordinal {
            break;
        }
        if position
            .continuation
            .is_none_or(|played| Some(played) == posting.played)
        {
            return Ok(Some(posting));
        }
    }
    Ok(None)
}

pub(super) fn unique_matching_postings<'a>(
    postings: PostingIter<'a>,
    position: PositionFilter,
    control: &'a SearchControl,
) -> impl Iterator<Item = Result<SearchPosting, QueryError>> + 'a {
    let mut accepted = None;
    postings.enumerate().filter_map(move |(work, posting)| {
        if work >= MAX_POSITION_WORK {
            return Some(Err(QueryError::WorkLimit));
        }
        if work.is_multiple_of(256) && control.expired() {
            return Some(Err(QueryError::Deadline));
        }
        let posting = match posting {
            Ok(posting) => posting,
            Err(error) => return Some(Err(error.into())),
        };
        if accepted == Some(posting.ordinal)
            || position
                .continuation
                .is_some_and(|played| posting.played != Some(played))
        {
            return None;
        }
        accepted = Some(posting.ordinal);
        Some(Ok(posting))
    })
}

fn apply_posting(summary: &mut GameSummary, posting: SearchPosting) {
    summary.position_match = Some(GamePositionMatch {
        ply: posting.ply,
        continuation: posting.played.map(|played| played.to_uci()),
    });
}

#[derive(Clone, Copy, Debug)]
pub struct GamePageRequest<'a> {
    pub filters: &'a GameFilters,
    pub position: Option<PositionFilter>,
    pub sort: GameSort,
    pub after: Option<PageKey>,
    pub page_size: usize,
    pub exact_count: bool,
}

pub fn search_games(
    connection: &Connection,
    postings: &SearchPostingsReader,
    request: GamePageRequest<'_>,
    control: &SearchControl,
) -> Result<GamePage, QueryError> {
    control.interrupt_sqlite(connection);
    let predicates = request.filters.predicates(request.sort);
    let page = match request.position {
        Some(position) => {
            let Some(group) = postings.get(position.key)? else {
                return Ok(GamePage {
                    games: Vec::new(),
                    after: None,
                    total: request.exact_count.then_some(0),
                });
            };
            let small_group =
                group.take(SMALL_POSITION_THRESHOLD + 1).count() <= SMALL_POSITION_THRESHOLD;
            if small_group || (predicates.sql.is_empty() && request.sort == GameSort::Ordinal) {
                position_first(connection, postings, request, position, predicates, control)?
            } else {
                metadata_first(connection, postings, request, predicates, control)?
            }
        }
        None => metadata_first(connection, postings, request, predicates, control)?,
    };
    Ok(page)
}

fn make_page(mut rows: Vec<(PageKey, GameSummary)>, limit: usize, total: Option<u64>) -> GamePage {
    let after = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|row| row.0)
    } else {
        None
    };
    GamePage {
        games: rows.into_iter().map(|(_, row)| row).collect(),
        after,
        total,
    }
}

fn position_first(
    connection: &Connection,
    postings: &SearchPostingsReader,
    request: GamePageRequest<'_>,
    position: PositionFilter,
    predicates: Predicates,
    control: &SearchControl,
) -> Result<GamePage, QueryError> {
    let sort = request.sort.expression();
    let sql = format!(
        "SELECT ordinal, {sort}, {SUMMARY_COLUMNS} FROM games WHERE ordinal = ?{}",
        predicates
            .sql
            .iter()
            .map(|clause| format!(" AND ({clause})"))
            .collect::<String>()
    );
    let mut statement = connection.prepare(&sql)?;
    let mut values = vec![Value::Integer(0)];
    values.extend(predicates.values);
    let begin = if request.sort == GameSort::Ordinal && !request.exact_count {
        request
            .after
            .map_or(0, |after| after.ordinal.saturating_add(1))
    } else {
        0
    };
    let Some(iter) = postings.seek(position.key, begin)? else {
        return Ok(make_page(
            Vec::new(),
            request.page_size,
            request.exact_count.then_some(0),
        ));
    };
    let mut rows = Vec::new();
    let mut total = 0;
    for posting in unique_matching_postings(iter, position, control) {
        let posting = posting?;
        values[0] = Value::Integer(i64::from(posting.ordinal));
        let found = statement
            .query_row(params_from_iter(&values), |row| {
                Ok((
                    PageKey {
                        ordinal: row.get(0)?,
                        value: row.get(1)?,
                    },
                    map_summary(row, 2)?,
                ))
            })
            .optional()?;
        if let Some((key, mut summary)) = found {
            total += 1;
            if request
                .after
                .is_none_or(|after| request.sort.compare(key, after).is_gt())
                && (request.sort != GameSort::Ordinal || rows.len() <= request.page_size)
            {
                apply_posting(&mut summary, posting);
                rows.push((key, summary));
            }
            if request.sort == GameSort::Ordinal
                && !request.exact_count
                && rows.len() > request.page_size
            {
                break;
            }
        }
    }
    if request.sort != GameSort::Ordinal {
        rows.sort_unstable_by(|lhs, rhs| request.sort.compare(lhs.0, rhs.0));
    }
    Ok(make_page(
        rows,
        request.page_size,
        request.exact_count.then_some(total),
    ))
}

fn metadata_first(
    connection: &Connection,
    postings: &SearchPostingsReader,
    request: GamePageRequest<'_>,
    predicates: Predicates,
    control: &SearchControl,
) -> Result<GamePage, QueryError> {
    let mut total = None;
    if request.exact_count && request.position.is_none() {
        total = Some(connection.query_row(
            &format!("SELECT count(*) FROM games{}", predicates.clause()),
            params_from_iter(&predicates.values),
            |row| row.get(0),
        )?);
    }

    let sort = request.sort.expression();
    let mut paging = Predicates::default();
    if let Some(after) = request
        .after
        .filter(|_| !request.exact_count || request.position.is_none())
    {
        let cmp = request.sort.comparator();
        if request.sort == GameSort::Ordinal {
            paging.add(format!("ordinal {cmp} ?"), i64::from(after.ordinal));
        } else {
            paging.add(format!("({sort}, ordinal) {cmp} (?, ?)"), after.value);
            paging.values.push(Value::Integer(i64::from(after.ordinal)));
        }
    }
    let predicates = predicates.and(paging);
    // Exact position counts may examine many metadata matches after filling the
    // page. Keep that scan narrow and read display metadata only for page rows.
    let count_position = request.exact_count && request.position.is_some();
    let projection = if count_position {
        String::new()
    } else {
        format!(", {SUMMARY_COLUMNS}")
    };
    let mut sql = format!(
        "SELECT ordinal, {sort}{projection} FROM games{} ORDER BY {}",
        predicates.clause(),
        request.sort.order()
    );
    if request.position.is_none() {
        sql.push_str(&format!(" LIMIT {}", request.page_size.saturating_add(1)));
    }
    let mut statement = connection.prepare(&sql)?;
    let mut page_metadata = count_position
        .then(|| {
            connection.prepare(&format!(
                "SELECT {SUMMARY_COLUMNS} FROM games WHERE ordinal = ?"
            ))
        })
        .transpose()?;
    let mut candidates = statement.query(params_from_iter(&predicates.values))?;
    let mut rows = Vec::new();
    let mut qualifying = 0;
    let mut work = 0usize;
    while let Some(row) = candidates.next()? {
        if work >= MAX_POSITION_WORK {
            return Err(QueryError::WorkLimit);
        }
        if work.is_multiple_of(256) && control.expired() {
            return Err(QueryError::Deadline);
        }
        work += 1;
        let key = PageKey {
            ordinal: row.get(0)?,
            value: row.get(1)?,
        };
        let mut posting = None;
        if let Some(position) = request.position {
            posting = matching_posting(postings, position, key.ordinal, control)?;
            if posting.is_none() {
                continue;
            }
        }
        qualifying += 1;
        if rows.len() <= request.page_size
            && request
                .after
                .is_none_or(|after| request.sort.compare(key, after).is_gt())
        {
            let mut summary = match &mut page_metadata {
                Some(statement) => statement.query_row([key.ordinal], |row| map_summary(row, 0))?,
                None => map_summary(row, 2)?,
            };
            if let Some(posting) = posting {
                apply_posting(&mut summary, posting);
            }
            rows.push((key, summary));
        }
        if (!request.exact_count || request.position.is_none()) && rows.len() > request.page_size {
            break;
        }
    }
    if count_position {
        total = Some(qualifying);
    }
    Ok(make_page(rows, request.page_size, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::postings::SearchPostingsWriter;
    use std::time::Duration;

    #[test]
    fn exact_position_count_keeps_page_metadata_and_order() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(&format!(
                "CREATE TABLE games (ordinal INTEGER PRIMARY KEY, date_lower INTEGER, {SUMMARY_COLUMNS});
                 INSERT INTO games (ordinal, date_lower, game_id, white_name, black_name, result,
                                    eco, time_control_category, plies, white_player_id, black_player_id)
                 VALUES (0, 20240101, x'000000000000000A', 'First', 'Opponent', '1-0', 'B90', 'classical', 20, 1, 2),
                        (1, 20240101, x'000000000000000B', 'Second', 'Opponent', '0-1', 'B91', 'classical', 20, 3, 2),
                        (2, 20240102, x'000000000000000C', 'Third', 'Opponent', '*', 'B92', 'classical', 20, 4, 2);"
            ))
            .unwrap();
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("games.postings");
        let count = SMALL_POSITION_THRESHOLD as u32 + 1;
        let key = PositionKey(7);
        let continuation = CompactMove::new(12, 28, None);
        let mut writer = SearchPostingsWriter::create(
            &output,
            u64::from(count),
            directory.path().join("scratch"),
        )
        .unwrap();
        for ordinal in 0..count {
            writer
                .push(SearchPosting {
                    key,
                    ordinal,
                    ply: 3,
                    played: Some(continuation),
                })
                .unwrap();
        }
        writer.finish().unwrap();
        let postings = SearchPostingsReader::open(output).unwrap();
        let filters = GameFilters {
            eco_any: ["B90", "B91"]
                .map(|code| EcoCode::parse(code).unwrap())
                .to_vec(),
            ..GameFilters::default()
        };
        let request = GamePageRequest {
            filters: &filters,
            position: Some(PositionFilter {
                key,
                continuation: Some(continuation),
            }),
            sort: GameSort::DateDesc,
            after: None,
            page_size: 1,
            exact_count: true,
        };
        let control = SearchControl::new(Duration::from_secs(5));
        let first = search_games(&connection, &postings, request, &control).unwrap();
        assert_eq!(first.total, Some(2));
        assert_eq!(first.games[0].id, "11");
        assert_eq!(first.games[0].white, "Second");
        assert_eq!(first.games[0].position_match.as_ref().unwrap().ply, 3);
        let second = search_games(
            &connection,
            &postings,
            GamePageRequest {
                after: first.after,
                ..request
            },
            &control,
        )
        .unwrap();
        assert_eq!(second.total, first.total);
        assert_eq!(second.games[0].id, "10");
        assert_eq!(second.games[0].white, "First");
        assert!(second.after.is_none());
    }
}
