//! A local MCP server for one existing tasks(id INTEGER PRIMARY KEY, title TEXT)
//! table. The trusted application provides the ID and title of one authorized
//! task on startup. Client input never controls that decision.
#![forbid(unsafe_code)]

use rusql::{
    agent::{Access, Policy, Session},
    v2::Snapshot,
    DatabaseResult, Row, Value,
};
use std::io;

fn task(snapshot: &Snapshot, id: i64) -> DatabaseResult<Vec<Row>> {
    snapshot
        .query_params("SELECT * FROM tasks WHERE id=?", &[Value::Integer(id)])?
        .take(2)
        .map(|row| row.map_err(Into::into))
        .collect()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(id), Some(title), None) =
        (args.next(), args.next(), args.next(), args.next())
    else {
        return Err("usage: reviewed_agent DATABASE APPROVED_ID APPROVED_TITLE".into());
    };
    let id: i64 = id.parse()?;
    let expected = vec![Value::Integer(id), Value::Text(title)];
    let policy = Policy {
        access: Access::Write,
        write_tables: vec!["tasks".into()],
        insert_only: true,
        max_changes: 1,
        ..Policy::default()
    };
    let mut session = Session::open_reviewed(path, policy, move |review| {
        // Only this new row can consume the single-row budget. Fail closed on
        // unexpected columns, query errors, or a row the host did not approve.
        review.affected == 1
            && review.changes.len() == 1
            && task(review.before, id).is_ok_and(|rows| rows.is_empty())
            && task(review.after, id)
                .is_ok_and(|rows| rows.as_slice() == std::slice::from_ref(&expected))
    })?;
    session.serve_mcp(io::stdin().lock(), io::stdout())?;
    Ok(())
}
