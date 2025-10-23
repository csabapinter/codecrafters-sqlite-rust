use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

use codecrafters_sqlite::{
    parse_count_query, parse_select_query, parse_table_columns, read_u16_be, value_matches_literal,
    value_to_string, Database, Literal, RequestedColumn, SelectQuery, Value,
    BTREE_HEADER_CELL_COUNT_OFF,
};

fn main() -> Result<()> {
    let args = env::args_os().collect::<Vec<_>>();

    // codecrafters harness always passes exactly two arguments: db, command
    let db_path = args.get(1).context("Missing <database path>")?;
    let db_path = PathBuf::from(db_path);
    let command = args.get(2).context("Missing <command>")?;
    let command = command.to_str().context("Command must be valid UTF-8")?;

    let mut db = Database::open(&db_path)?;

    match command {
        // report file metadata that lives in the header
        ".dbinfo" => {
            let page_size = db.page_size();
            let number_of_tables = read_u16_be(
                db.schema_header(),
                BTREE_HEADER_CELL_COUNT_OFF,
                "schema table count",
            )?;

            println!("database page size: {}", page_size);
            println!("number of tables: {}", number_of_tables);
        }
        // enumerate user tables (skip internal sqlite_ tables)
        ".tables" => {
            let mut tables = db
                .schema_entries()?
                .into_iter()
                .filter(|entry| !entry.tbl_name.starts_with("sqlite_"))
                .map(|entry| entry.tbl_name)
                .collect::<Vec<_>>();
            tables.sort();
            println!("{}", tables.join(" "));
        }
        _ => {
            // COUNT(*) queries share most plumbing with SELECT, but simply print row count
            if let Some(table_name) = parse_count_query(command) {
                let entry = db
                    .schema_entries()?
                    .into_iter()
                    .find(|schema| schema.tbl_name.eq_ignore_ascii_case(&table_name))
                    .with_context(|| format!("table '{}' not found", table_name))?;
                let count = db.count_table_rows(entry.root_page)?;
                println!("{}", count);
            // regular SELECT query path: identify requested columns, optional filter, and stream rows
            } else if let Some(query) = parse_select_query(command) {
                let SelectQuery {
                    columns: select_columns,
                    table: table_name,
                    filter,
                } = query;

                // schema lookup gives us both the root b-tree page and the CREATE TABLE SQL
                let entry = db
                    .schema_entries()?
                    .into_iter()
                    .find(|schema| schema.tbl_name.eq_ignore_ascii_case(&table_name))
                    .with_context(|| format!("table '{}' not found", table_name))?;
                let sql = entry
                    .sql
                    .as_deref()
                    .context("table schema missing SQL definition")?;
                let columns = parse_table_columns(sql)?;

                // we only decode each column once even if reused by SELECT/WHERE
                let mut requested_columns = Vec::new();
                let mut index_positions: HashMap<usize, usize> = HashMap::new();
                let mut select_positions = Vec::with_capacity(select_columns.len());

                for column in &select_columns {
                    let (index, info) = columns
                        .iter()
                        .enumerate()
                        .find(|(_, info)| info.name.eq_ignore_ascii_case(column))
                        .with_context(|| {
                            format!(
                                "column '{}' not found in table '{}'",
                                column, entry.tbl_name
                            )
                        })?;
                    let pos = *index_positions.entry(index).or_insert_with(|| {
                        let pos = requested_columns.len();
                        requested_columns.push(RequestedColumn {
                            index,
                            is_rowid_alias: info.is_rowid_alias,
                        });
                        pos
                    });
                    select_positions.push(pos);
                }

                // track the filter column (if any) and align it with the decoded column indices
                let mut filter_info: Option<(usize, Literal)> = None;
                if let Some(ref filter_clause) = filter {
                    let (index, info) = columns
                        .iter()
                        .enumerate()
                        .find(|(_, info)| info.name.eq_ignore_ascii_case(&filter_clause.column))
                        .with_context(|| {
                            format!(
                                "column '{}' not found in table '{}'",
                                filter_clause.column, entry.tbl_name
                            )
                        })?;
                    let pos = *index_positions.entry(index).or_insert_with(|| {
                        let pos = requested_columns.len();
                        requested_columns.push(RequestedColumn {
                            index,
                            is_rowid_alias: info.is_rowid_alias,
                        });
                        pos
                    });
                    filter_info = Some((pos, filter_clause.value.clone()));
                }

                let rows = match filter.as_ref() {
                    Some(filter_clause) => {
                        if let Some(index_entry) =
                            db.find_index_for_column(&table_name, &filter_clause.column)?
                        {
                            if index_entry.columns.len() == 1 {
                                let rowids = db.scan_index_eq(
                                    index_entry.root_page,
                                    &filter_clause.value,
                                    index_entry.columns.len(),
                                )?;
                                let mut rows = Vec::new();
                                for rowid in rowids {
                                    if let Some(row) = db.fetch_table_row(
                                        entry.root_page,
                                        rowid,
                                        &requested_columns,
                                    )? {
                                        rows.push(row);
                                    }
                                }
                                rows
                            } else {
                                db.select_rows(entry.root_page, &requested_columns)?
                            }
                        } else {
                            db.select_rows(entry.root_page, &requested_columns)?
                        }
                    }
                    None => db.select_rows(entry.root_page, &requested_columns)?,
                };

                // output rows in SELECT column order, reapplying the literal filter if we had to scan
                for row in rows.into_iter() {
                    if let Some((filter_pos, literal)) = filter_info.as_ref() {
                        if !value_matches_literal(&row[*filter_pos], literal) {
                            continue;
                        }
                    }

                    let mut rendered_cells = Vec::with_capacity(select_positions.len());
                    for &pos in &select_positions {
                        rendered_cells.push(value_to_string(&row[pos]));
                    }
                    println!("{}", rendered_cells.join("|"));
                }
            } else {
                bail!("Missing or invalid command passed: {}", command);
            }
        }
    }

    Ok(())
}
