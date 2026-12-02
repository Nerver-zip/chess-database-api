//! Exact result-set summaries over the same predicate and occurrences as game search.

use super::control::SearchControl;
use super::metadata::TimeControlSpeed;
use super::postings::SearchPostingsReader;
use super::query::{
    matching_posting, unique_matching_postings, EcoCode, GameFilters, PlayerSelector, PlayerSide,
    PositionFilter, QueryError, SearchCondition, MAX_POSITION_WORK, SMALL_POSITION_THRESHOLD,
};
use chess_database_core::GameResult;
use rusqlite::functions::{Aggregate, Context, FunctionFlags};
use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

const MAX_METADATA_WORK: usize = 4_000_000;
const ECO_BUCKETS: usize = 500;
const ECO_TOP: usize = 10;
const SUMMARY_COLUMNS: &str = "result, white_rating, black_rating, eco, time_control_category";

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Outcomes {
    pub white_wins: u64,
    pub draws: u64,
    pub black_wins: u64,
    pub unknown: u64,
    pub known: u64,
}

#[derive(Debug, Default, Deserialize, Serialize)]
pub struct PlayerOutcomes {
    pub wins: u64,
    pub draws: u64,
    pub losses: u64,
    pub unknown: u64,
    pub total_games: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RatingSummary {
    pub mean: Option<f64>,
    pub known_games: u64,
    pub missing_games: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Ratings {
    pub white: RatingSummary,
    pub black: RatingSummary,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct EcoCount {
    pub eco: String,
    pub games: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct EcoDistribution {
    pub top: Vec<EcoCount>,
    pub missing_games: u64,
    pub other_games: u64,
    pub truncated: bool,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct TimeControlCount {
    pub category: TimeControlSpeed,
    pub games: u64,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct ResultSetSummary {
    pub total_games: u64,
    pub outcomes: Outcomes,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player_outcomes: Option<PlayerOutcomes>,
    pub ratings: Ratings,
    pub eco_distribution: EcoDistribution,
    pub time_control_distribution: Vec<TimeControlCount>,
}

#[derive(Default)]
struct ObservedRating {
    sum: u64,
    known: u64,
}

impl ObservedRating {
    fn observe(&mut self, value: Option<u16>) {
        if let Some(value) = value {
            self.sum += u64::from(value);
            self.known += 1;
        }
    }

    fn finish(self, total: u64) -> RatingSummary {
        RatingSummary {
            mean: (self.known > 0).then(|| self.sum as f64 / self.known as f64),
            known_games: self.known,
            missing_games: total - self.known,
        }
    }
}

struct Counts {
    total: u64,
    outcomes: Outcomes,
    relative: Option<PlayerOutcomes>,
    white: ObservedRating,
    black: ObservedRating,
    eco: [u64; ECO_BUCKETS],
    missing_eco: u64,
    speeds: [u64; TimeControlSpeed::ALL.len()],
}

impl Counts {
    fn new(relative: bool) -> Self {
        Self {
            total: 0,
            outcomes: Outcomes::default(),
            relative: relative.then(PlayerOutcomes::default),
            white: ObservedRating::default(),
            black: ObservedRating::default(),
            eco: [0; ECO_BUCKETS],
            missing_eco: 0,
            speeds: [0; TimeControlSpeed::ALL.len()],
        }
    }

    fn add(
        &mut self,
        result: &str,
        white: Option<u16>,
        black: Option<u16>,
        eco: Option<&str>,
        speed: &str,
        color: Option<u8>,
    ) -> rusqlite::Result<()> {
        let result = GameResult::from_str_lenient(result);
        let speed = TimeControlSpeed::ALL
            .iter()
            .position(|value| value.as_str() == speed)
            .ok_or_else(|| {
                rusqlite::Error::InvalidParameterName(
                    "invalid catalog time-control category".into(),
                )
            })?;
        self.total += 1;
        match result {
            GameResult::WhiteWins => self.outcomes.white_wins += 1,
            GameResult::Draw => self.outcomes.draws += 1,
            GameResult::BlackWins => self.outcomes.black_wins += 1,
            GameResult::Star => self.outcomes.unknown += 1,
        }
        if result != GameResult::Star {
            self.outcomes.known += 1;
        }
        if let Some(relative) = &mut self.relative {
            if let Some(color @ (1 | 2)) = color {
                relative.total_games += 1;
                match (result, color) {
                    (GameResult::WhiteWins, 1) | (GameResult::BlackWins, 2) => relative.wins += 1,
                    (GameResult::WhiteWins | GameResult::BlackWins, _) => relative.losses += 1,
                    (GameResult::Draw, _) => relative.draws += 1,
                    (GameResult::Star, _) => relative.unknown += 1,
                }
            } else {
                self.relative = None;
            }
        }
        self.white.observe(white);
        self.black.observe(black);
        if let Some(code) = eco
            .and_then(EcoCode::parse)
            .filter(|code| eco == Some(code.as_str()))
        {
            self.eco[code.slot()] += 1;
        } else {
            self.missing_eco += 1;
        }
        self.speeds[speed] += 1;
        Ok(())
    }

    fn add_row(&mut self, row: &Row<'_>, start: usize) -> rusqlite::Result<()> {
        self.add(
            row.get_ref(start)?.as_str()?,
            row.get(start + 1)?,
            row.get(start + 2)?,
            row.get_ref(start + 3)?.as_str_or_null()?,
            row.get_ref(start + 4)?.as_str()?,
            row.get(start + 5)?,
        )
    }

    fn finish(self) -> ResultSetSummary {
        let mut observed: Vec<_> = self
            .eco
            .into_iter()
            .enumerate()
            .filter(|entry| entry.1 != 0)
            .collect();
        observed.sort_unstable_by_key(|&(slot, games)| (std::cmp::Reverse(games), slot));
        let other_games = observed.iter().skip(ECO_TOP).map(|entry| entry.1).sum();
        let top = observed
            .into_iter()
            .take(ECO_TOP)
            .map(|(slot, games)| EcoCount {
                eco: EcoCode::from_slot(slot).as_str().into(),
                games,
            })
            .collect();
        ResultSetSummary {
            total_games: self.total,
            outcomes: self.outcomes,
            player_outcomes: self.relative,
            ratings: Ratings {
                white: self.white.finish(self.total),
                black: self.black.finish(self.total),
            },
            eco_distribution: EcoDistribution {
                top,
                missing_games: self.missing_eco,
                other_games,
                truncated: other_games > 0,
            },
            time_control_distribution: TimeControlSpeed::ALL
                .into_iter()
                .zip(self.speeds)
                .map(|(category, games)| TimeControlCount { category, games })
                .collect(),
        }
    }
}

// One SQLite aggregate over a bounded input. It keeps fixed counters and does
// not sort or materialize the matching game rows.
struct SqlSummary {
    relative: bool,
}

impl Aggregate<Counts, String> for SqlSummary {
    fn init(&self, _: &mut Context<'_>) -> rusqlite::Result<Counts> {
        Ok(Counts::new(self.relative))
    }

    fn step(&self, row: &mut Context<'_>, counts: &mut Counts) -> rusqlite::Result<()> {
        counts.add(
            row.get_raw(0).as_str()?,
            row.get(1)?,
            row.get(2)?,
            row.get_raw(3).as_str_or_null()?,
            row.get_raw(4).as_str()?,
            row.get(5)?,
        )
    }

    fn finalize(&self, _: &mut Context<'_>, counts: Option<Counts>) -> rusqlite::Result<String> {
        let summary = counts
            .unwrap_or_else(|| Counts::new(self.relative))
            .finish();
        serde_json::to_string(&summary)
            .map_err(|error| rusqlite::Error::UserFunctionError(Box::new(error)))
    }
}

fn single_player(connection: &Connection, selector: &PlayerSelector) -> rusqlite::Result<bool> {
    match selector {
        PlayerSelector::Id(_) => Ok(true),
        PlayerSelector::Ids(ids) => Ok(ids.len() == 1),
        PlayerSelector::Name(name) => connection.query_row(
            "SELECT count(*) = 1 FROM (
                SELECT DISTINCT player_id FROM player_names WHERE normalized_name = ? LIMIT 2
             )",
            [name],
            |row| row.get(0),
        ),
    }
}

fn perspective(
    connection: &Connection,
    filters: &GameFilters,
) -> rusqlite::Result<SearchCondition> {
    let literal = |sql: &str| SearchCondition {
        sql: sql.into(),
        values: Vec::new(),
    };
    if let Some(primary) = &filters.player {
        if single_player(connection, primary)? {
            return Ok(match filters.player_side {
                PlayerSide::Either => filters.perspective_expression(primary),
                PlayerSide::White => literal("1"),
                PlayerSide::Black => literal("2"),
            });
        }
    } else if let (Some(white), None) = (&filters.white, &filters.black) {
        if single_player(connection, white)? {
            return Ok(literal("1"));
        }
    } else if let (None, Some(black)) = (&filters.white, &filters.black) {
        if single_player(connection, black)? {
            return Ok(literal("2"));
        }
    }
    Ok(literal("NULL"))
}

pub fn summarize_games(
    connection: &Connection,
    postings: &SearchPostingsReader,
    filters: &GameFilters,
    position: Option<PositionFilter>,
    control: &SearchControl,
) -> Result<ResultSetSummary, QueryError> {
    if control.expired() {
        return Err(QueryError::Deadline);
    }
    control.interrupt_sqlite(connection);
    let predicate = filters.condition();
    let has_predicates = !predicate.values.is_empty();
    let perspective = perspective(connection, filters)?;
    let relative = perspective.sql != "NULL";
    let projection = format!("{SUMMARY_COLUMNS}, {} AS player_color", perspective.sql);
    let mut values = perspective.values;
    values.extend(predicate.values);
    let Some(position) = position else {
        return summarize_metadata(connection, &projection, &predicate.sql, values, relative);
    };

    let mut count = Counts::new(relative);
    let Some(group) = postings.get(position.key)? else {
        return Ok(count.finish());
    };
    // Small groups can use primary-key probes. A broad unfiltered position
    // also starts from postings so that an absent continuation is cheap.
    let position_first = !has_predicates
        || group.take(SMALL_POSITION_THRESHOLD + 1).count() <= SMALL_POSITION_THRESHOLD;
    if position_first {
        let mut statement = connection.prepare(&format!(
            "SELECT {projection} FROM games WHERE ({}) AND ordinal = ?",
            predicate.sql
        ))?;
        values.push(Value::Null);
        let ordinal_binding = values.len() - 1;
        let group = postings
            .get(position.key)?
            .expect("verified position group");
        let mut matched = 0;
        for posting in unique_matching_postings(group, position, control) {
            values[ordinal_binding] = Value::Integer(i64::from(posting?.ordinal));
            matched += 1;
            statement
                .query_row(params_from_iter(&values), |row| count.add_row(row, 0))
                .optional()?;
        }
        tracing::debug!(matched, total = count.total, "Position-first summary work");
    } else {
        let mut statement = connection.prepare(&format!(
            "SELECT ordinal, {projection} FROM games WHERE {}",
            predicate.sql
        ))?;
        let mut rows = statement.query(params_from_iter(values))?;
        let mut examined = 0;
        while let Some(row) = rows.next()? {
            if examined == MAX_POSITION_WORK {
                return Err(QueryError::WorkLimit);
            }
            if examined % 256 == 0 && control.expired() {
                return Err(QueryError::Deadline);
            }
            examined += 1;
            if matching_posting(postings, position, row.get(0)?, control)?.is_some() {
                count.add_row(row, 1)?;
            }
        }
        tracing::debug!(examined, total = count.total, "Metadata-first summary work");
    }
    if control.expired() {
        return Err(QueryError::Deadline);
    }
    Ok(count.finish())
}

fn summarize_metadata(
    connection: &Connection,
    projection: &str,
    predicate: &str,
    values: Vec<Value>,
    relative: bool,
) -> Result<ResultSetSummary, QueryError> {
    const FUNCTION: &str = "game_result_summary";
    const ARITY: i32 = 6;
    connection.create_aggregate_function(
        FUNCTION,
        ARITY,
        FunctionFlags::SQLITE_DIRECTONLY,
        SqlSummary { relative },
    )?;
    let sql = format!(
        "SELECT {FUNCTION}({SUMMARY_COLUMNS}, player_color)
         FROM (SELECT {projection} FROM games WHERE {predicate} LIMIT {})",
        MAX_METADATA_WORK + 1
    );
    let raw: rusqlite::Result<String> =
        connection.query_row(&sql, params_from_iter(values), |row| row.get(0));
    let removed = connection.remove_function(FUNCTION, ARITY);
    let raw = raw?;
    removed?;
    let summary: ResultSetSummary = serde_json::from_str(&raw)?;
    if summary.total_games > MAX_METADATA_WORK as u64 {
        return Err(QueryError::WorkLimit);
    }
    tracing::debug!(examined = summary.total_games, "Metadata summary work");
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::postings::{SearchPosting, SearchPostingsWriter};
    use crate::search::query::Range;
    use chess_database_core::{CompactMove, PositionKey};
    use std::time::Duration;

    #[test]
    fn summary_counts_catalog_games_and_unique_postings_independently() {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::open_in_memory().unwrap();
        connection.execute_batch(
            "CREATE TABLE games (
                ordinal INTEGER PRIMARY KEY, result TEXT, white_rating INTEGER, black_rating INTEGER,
                eco TEXT, time_control_category TEXT, white_player_id INTEGER, black_player_id INTEGER,
                date_lower INTEGER, date_upper INTEGER
             );
             INSERT INTO games VALUES
                (0, '1-0', 2000, NULL, 'A00', 'blitz', 1, 2, 20240101, 20240131),
                (1, '0-1', NULL, 2400, 'A01', 'rapid', 2, 1, 20240201, 20240229),
                (2, '*', 2200, 2000, NULL, 'unknown', 3, 1, NULL, NULL),
                (3, '1/2-1/2', 2400, 2200, 'A00', 'other_format', 1, 3, 20240201, 20240229),
                (4, '0-1', NULL, NULL, 'A02', 'classical', 3, 1, 20250101, 20251231),
                (5, '1/2-1/2', NULL, NULL, 'A03', 'bullet', 4, 5, NULL, NULL),
                (6, '1/2-1/2', NULL, NULL, 'A04', 'bullet', 4, 5, NULL, NULL),
                (7, '1/2-1/2', NULL, NULL, 'A05', 'bullet', 4, 5, NULL, NULL),
                (8, '1/2-1/2', NULL, NULL, 'A06', 'bullet', 4, 5, NULL, NULL),
                (9, '1/2-1/2', NULL, NULL, 'A07', 'bullet', 4, 5, NULL, NULL),
                (10, '1/2-1/2', NULL, NULL, 'A08', 'bullet', 4, 5, NULL, NULL),
                (11, '1/2-1/2', NULL, NULL, 'A09', 'bullet', 4, 5, NULL, NULL),
                (12, '1/2-1/2', NULL, NULL, 'A10', 'bullet', 4, 5, NULL, NULL),
                (13, '1/2-1/2', NULL, NULL, 'A11', 'bullet', 4, 5, NULL, NULL),
                (14, '1/2-1/2', NULL, NULL, 'A12', 'bullet', 1, 1, NULL, NULL);",
        ).unwrap();
        let key = PositionKey(7);
        let first = CompactMove::new(12, 28, None);
        let second = CompactMove::new(11, 27, None);
        let output = directory.path().join("summary.postings");
        let mut writer =
            SearchPostingsWriter::create(&output, 15, directory.path().join("scratch")).unwrap();
        for (ordinal, ply, played) in [
            (0, 1, Some(first)),
            (0, 3, Some(second)),
            (1, 2, None),
            (2, 1, Some(second)),
            (3, 0, Some(first)),
            (4, 2, Some(second)),
        ] {
            writer
                .push(SearchPosting {
                    key,
                    ordinal,
                    ply,
                    played,
                })
                .unwrap();
        }
        writer.finish().unwrap();
        let postings = SearchPostingsReader::open(output).unwrap();
        let control = SearchControl::new(Duration::from_secs(5));
        let all = summarize_games(
            &connection,
            &postings,
            &GameFilters::default(),
            None,
            &control,
        )
        .unwrap();
        assert_eq!(all.total_games, 15);
        assert_eq!(
            (
                all.outcomes.white_wins,
                all.outcomes.draws,
                all.outcomes.black_wins,
                all.outcomes.unknown,
                all.outcomes.known
            ),
            (1, 11, 2, 1, 14)
        );
        assert_eq!(
            (
                all.ratings.white.mean,
                all.ratings.white.known_games,
                all.ratings.white.missing_games
            ),
            (Some(2200.0), 3, 12)
        );
        assert_eq!(
            (
                all.ratings.black.mean,
                all.ratings.black.known_games,
                all.ratings.black.missing_games
            ),
            (Some(2200.0), 3, 12)
        );
        assert_eq!(
            (
                all.eco_distribution.missing_games,
                all.eco_distribution.other_games,
                all.eco_distribution.truncated
            ),
            (1, 3, true)
        );
        assert_eq!(
            all.eco_distribution
                .top
                .iter()
                .map(|entry| entry.eco.as_str())
                .collect::<Vec<_>>(),
            ["A00", "A01", "A02", "A03", "A04", "A05", "A06", "A07", "A08", "A09"]
        );
        assert_eq!(all.eco_distribution.top[0].games, 2);
        assert_eq!(
            all.time_control_distribution
                .iter()
                .map(|entry| entry.games)
                .collect::<Vec<_>>(),
            [10, 1, 1, 1, 1, 1]
        );

        let select_player = GameFilters {
            player: Some(PlayerSelector::Id(1)),
            ..GameFilters::default()
        };
        let all_selected =
            summarize_games(&connection, &postings, &select_player, None, &control).unwrap();
        assert_eq!(all_selected.total_games, 6);
        assert!(
            all_selected.player_outcomes.is_none(),
            "the same player appears on both colors in game 14"
        );
        let position = |continuation| Some(PositionFilter { key, continuation });
        let positioned = summarize_games(
            &connection,
            &postings,
            &select_player,
            position(None),
            &control,
        )
        .unwrap();
        assert_eq!(positioned.total_games, 5, "terminal occurrence is included");
        let relative = positioned.player_outcomes.unwrap();
        assert_eq!(
            (
                relative.wins,
                relative.losses,
                relative.draws,
                relative.unknown,
                relative.total_games
            ),
            (3, 0, 1, 1, 5)
        );

        let filtered = GameFilters {
            player: Some(PlayerSelector::Ids(vec![1, 2])),
            eco_any: vec![
                EcoCode::parse("A00").unwrap(),
                EcoCode::parse("A01").unwrap(),
            ],
            date: Range {
                min: Some(20240116),
                max: Some(20240216),
            },
            ..GameFilters::default()
        };
        let unique =
            summarize_games(&connection, &postings, &filtered, position(None), &control).unwrap();
        assert_eq!(unique.total_games, 3);
        assert!(unique.player_outcomes.is_none());
        let second_move = summarize_games(
            &connection,
            &postings,
            &filtered,
            position(Some(second)),
            &control,
        )
        .unwrap();
        assert_eq!(
            second_move.total_games, 1,
            "the later matching continuation selects game 0 once"
        );
        assert_eq!(second_move.outcomes.white_wins, 1);

        control.cancel();
        assert!(matches!(
            summarize_games(&connection, &postings, &filtered, position(None), &control),
            Err(QueryError::Deadline)
        ));
    }

    #[test]
    fn an_over_budget_position_summary_returns_an_error() {
        let directory = tempfile::tempdir().unwrap();
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE games(ordinal INTEGER PRIMARY KEY, result TEXT, white_rating INTEGER,
              black_rating INTEGER, eco TEXT, time_control_category TEXT);",
            )
            .unwrap();
        let key = PositionKey(9);
        let output = directory.path().join("budget.postings");
        let mut writer = SearchPostingsWriter::create(
            &output,
            MAX_POSITION_WORK as u64 + 1,
            directory.path().join("scratch"),
        )
        .unwrap();
        for ordinal in 0..=MAX_POSITION_WORK as u32 {
            writer
                .push(SearchPosting {
                    key,
                    ordinal,
                    ply: 0,
                    played: None,
                })
                .unwrap();
        }
        writer.finish().unwrap();
        let postings = SearchPostingsReader::open(output).unwrap();
        let position = PositionFilter {
            key,
            continuation: Some(CompactMove::new(12, 28, None)),
        };
        assert!(matches!(
            summarize_games(
                &connection,
                &postings,
                &GameFilters::default(),
                Some(position),
                &SearchControl::new(Duration::from_secs(5))
            ),
            Err(QueryError::WorkLimit)
        ));
    }
}
