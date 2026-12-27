use rusql::agent::{Policy, Session};
use rusql::{Database, Value};

#[test]
fn query_analysis_reports_plan_counters_costs_and_index_advice() {
    let directory = std::env::temp_dir().join(format!("rusql-analysis-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("analysis.db");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute_atomic(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, owner TEXT, score INTEGER NOT NULL);
             CREATE INDEX items_owner ON items(owner);
             INSERT INTO items VALUES(1, 'a', 1), (2, 'b', 2);",
        )
        .unwrap();
        let analyzed = db
            .analyze_query(
                "SELECT score FROM items WHERE owner = ? AND score > ?",
                &[Value::Text("a".into()), Value::Integer(0)],
            )
            .unwrap();
        assert!(analyzed.commit_seq > 0);
        assert_eq!(analyzed.counters.rows_returned, 1);
        assert!(analyzed.counters.work_steps > 0);
        assert!(!analyzed.plan.is_empty());
        assert!(analyzed.plan[0].estimated_rows.is_some());
        assert!(analyzed.plan.iter().any(|step| step.cost.is_some()));
        assert!(
            analyzed.suggestions.is_empty(),
            "{:?}",
            analyzed.suggestions
        );
        let json = analyzed.to_json_string();
        for key in ["plan", "counters", "suggestions", "commit_seq"] {
            assert!(json.contains(&format!("\"{key}\"")), "{json}");
        }
        let advice = db
            .analyze_query(
                "SELECT score FROM items WHERE score = ?",
                &[Value::Integer(2)],
            )
            .unwrap();
        assert_eq!(advice.suggestions.len(), 1, "{:?}", advice.suggestions);
        let suggestion = &advice.suggestions[0];
        assert_eq!(suggestion.table, "items");
        assert_eq!(suggestion.columns, vec!["score".to_string()]);
        assert!(suggestion.statement.contains("CREATE INDEX"));
        assert!(suggestion.statement.contains("\"score\""));
        assert!(db
            .analyze_query("DELETE FROM items WHERE id = 1", &[])
            .is_err());
    }
    let mut session = Session::open(&path, Policy::default()).unwrap();
    let reply = session
        .handle(r#"{"op":"analyze","sql":"SELECT score FROM items WHERE score = ?","params":[2]}"#);
    assert!(reply.contains(r#""ok":true"#), "{reply}");
    assert!(reply.contains(r#""plan""#), "{reply}");
    assert!(reply.contains(r#""suggestions""#), "{reply}");
    drop(session);
    std::fs::remove_dir_all(&directory).unwrap();
}
