//! Record read-only ECO query plans and SQLite work against a published catalog.

use chess_database_index::search::{
    catalog::SearchCatalog,
    control::SearchControl,
    query::{EcoCode, GameFilters, PlayerSelector},
};
use rusqlite::{params_from_iter, Connection, StatementStatus};
use serde_json::{json, Value};
use std::{
    error::Error,
    path::Path,
    time::{Duration, Instant},
};

// Match the HTTP metadata page projection in search/query.rs.
const GAME_PAGE_COLUMNS: &str =
    "game_id, white_name, black_name, white_rating, black_rating, result, date_original,
     event_name, site_name, round_name, eco, time_control, time_control_category, plies,
     starting_fen, source_id, broadcast_url, white_player_id, black_player_id, event_id,
     white_fide_id, black_fide_id";

fn measure(
    connection: &Connection,
    sql: &str,
    values: &[rusqlite::types::Value],
) -> rusqlite::Result<Value> {
    let plan = connection
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
        .query_map(params_from_iter(values), |row| row.get::<_, String>(3))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut statement = connection.prepare(sql)?;
    let start = Instant::now();
    let first_column = statement
        .query_map(params_from_iter(values), |row| row.get::<_, u64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "plan": plan,
        "elapsed_us": start.elapsed().as_micros(),
        "returned_rows": first_column.len(),
        "first_column": first_column.first(),
        "binds": statement.parameter_count(),
        "sorts": statement.get_status(StatementStatus::Sort),
        "vm_steps": statement.get_status(StatementStatus::VmStep),
        "fullscan_steps": statement.get_status(StatementStatus::FullscanStep),
        "statement_bytes": statement.get_status(StatementStatus::MemUsed),
    }))
}

fn main() -> Result<(), Box<dyn Error>> {
    let paths: Vec<_> = std::env::args_os().skip(1).collect();
    assert!(
        !paths.is_empty(),
        "Pass one or more published catalog paths"
    );
    for path in paths {
        let catalog = SearchCatalog::open(Path::new(&path))?;
        let connection = catalog.connection();
        let variable_limit: String = connection.query_row(
            "SELECT compile_options FROM pragma_compile_options
             WHERE compile_options LIKE 'MAX_VARIABLE_NUMBER=%'",
            [],
            |row| row.get(0),
        )?;
        let temp_store: i64 = connection.query_row("PRAGMA temp_store", [], |row| row.get(0))?;
        let player: i64 = connection.query_row(
            "SELECT white_player_id FROM games WHERE eco = 'B90' ORDER BY ordinal LIMIT 1",
            [],
            |row| row.get(0),
        )?;
        let mut cases = Vec::new();
        let mut all_codes = None;
        for count in [1, 10, 20, 40, 80, 100, 500] {
            let eco_any = if count == 500 {
                ('A'..='E')
                    .flat_map(|group| (0..100).map(move |code| format!("{group}{code:02}")))
                    .collect::<Vec<_>>()
            } else {
                let first = if count == 1 { 90 } else { 100 - count };
                (first..first + count)
                    .map(|code| format!("B{code:02}"))
                    .collect()
            }
            .iter()
            .map(|code| EcoCode::parse(code).unwrap())
            .collect::<Vec<_>>();
            for selective in [false, true] {
                let condition = GameFilters {
                    eco_any: eco_any.clone(),
                    player: selective.then_some(PlayerSelector::Id(player as u64)),
                    ..Default::default()
                }
                .condition();
                let from = format!("FROM games WHERE {}", condition.sql);
                let exact = measure(
                    connection,
                    &format!("SELECT count(*) {from}"),
                    &condition.values,
                )?;
                let ordinal = measure(
                    connection,
                    &format!(
                        "SELECT ordinal, ordinal, {GAME_PAGE_COLUMNS} {from}
                         ORDER BY ordinal ASC, ordinal ASC LIMIT 6"
                    ),
                    &condition.values,
                )?;
                let date_sorted = measure(
                    connection,
                    &format!(
                        "SELECT ordinal, coalesce(date_lower,-1), {GAME_PAGE_COLUMNS} {from}
                              ORDER BY coalesce(date_lower,-1) DESC, ordinal DESC LIMIT 6"
                    ),
                    &condition.values,
                )?;
                cases.push(
                    json!({"codes": count, "selective": selective, "exact": exact,
                                  "ordinal_page": ordinal, "date_page": date_sorted}),
                );
                if count == 500 && !selective {
                    all_codes = Some((from, condition.values));
                }
            }
        }
        let (from, values) = all_codes.expect("500-code probe");
        let control = SearchControl::new(Duration::from_millis(1));
        control.interrupt_sqlite(connection);
        let start = Instant::now();
        let aborted = connection.query_row(
            &format!("SELECT sum(length(white_name)) {from}"),
            params_from_iter(&values),
            |row| row.get::<_, u64>(0),
        );
        let cancelled_us = start.elapsed().as_micros();
        assert!(
            matches!(aborted, Err(rusqlite::Error::SqliteFailure(error, _))
                         if error.code == rusqlite::ErrorCode::OperationInterrupted)
        );
        let recovery = SearchControl::new(Duration::from_secs(2));
        recovery.interrupt_sqlite(connection);
        assert_eq!(
            connection.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))?,
            1
        );
        println!(
            "{}",
            serde_json::to_string(&json!({
                "snapshot": Path::new(&path).canonicalize()?.ancestors().nth(2).and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned()),
                "sqlite": rusqlite::version(),
                "variable_limit": variable_limit,
                "temp_store": temp_store,
                "selective_player": player.to_string(),
                "cases": cases,
                "cancellation_us": cancelled_us,
                "connection_recovered": true,
            }))?
        );
    }
    Ok(())
}
