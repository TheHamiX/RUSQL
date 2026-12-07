use crate::PreparedStatement;
use std::collections::VecDeque;
const SQL_BUDGET: usize = 1024 * 1024;
pub(crate) struct StatementCache {
    capacity: usize,
    bytes: usize,
    entries: VecDeque<PreparedStatement>,
}
impl Default for StatementCache {
    fn default() -> Self {
        Self {
            capacity: 32,
            bytes: 0,
            entries: VecDeque::new(),
        }
    }
}
impl StatementCache {
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.trim();
    }
    fn trim(&mut self) {
        while self.entries.len() > self.capacity || self.bytes > SQL_BUDGET {
            self.bytes -= self
                .entries
                .pop_front()
                .expect("nonempty cache")
                .inner
                .sql
                .len();
        }
    }
    pub fn get(&mut self, sql: &str) -> Option<PreparedStatement> {
        let index = self.entries.iter().position(|p| p.inner.sql == sql)?;
        let entry = self.entries.remove(index)?;
        self.entries.push_back(entry.clone());
        Some(entry)
    }
    pub fn insert(&mut self, prepared: PreparedStatement) {
        if self.capacity == 0 || prepared.inner.sql.len() > SQL_BUDGET {
            return;
        }
        self.bytes += prepared.inner.sql.len();
        self.entries.push_back(prepared);
        self.trim();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    fn prepared(sql: &str) -> PreparedStatement {
        PreparedStatement::parse(sql).unwrap()
    }
    #[test]
    fn exact_keys_lru_shrinking_and_owned_handles() {
        let mut c = StatementCache::default();
        c.set_capacity(2);
        let a = prepared("SELECT ?");
        let b = prepared("SELECT 2");
        c.insert(a.clone());
        c.insert(b.clone());
        assert!(Arc::ptr_eq(&a.inner, &c.get("SELECT ?").unwrap().inner));
        assert!(c.get("select ?").is_none());
        c.insert(prepared("SELECT 3"));
        assert!(c.get("SELECT 2").is_none());
        assert_eq!(a.parameter_count(), 1);
        c.set_capacity(1);
        assert_eq!(c.entries.len(), 1);
        c.set_capacity(0);
        assert_eq!(c.bytes, 0);
        assert!(c.entries.is_empty());
        c.insert(a.clone());
        assert!(c.entries.is_empty());
        assert_eq!(a.parameter_count(), 1);
    }
    #[test]
    fn aggregate_byte_budget_and_oversize_bypass() {
        let mut c = StatementCache::default();
        let a = prepared(&format!("SELECT 1 --{}", "a".repeat(SQL_BUDGET / 2)));
        let b = prepared(&format!("SELECT 2 --{}", "b".repeat(SQL_BUDGET / 2)));
        c.insert(a.clone());
        c.insert(b.clone());
        assert_eq!(c.entries.len(), 1);
        assert!(c.get(&a.inner.sql).is_none());
        let huge = prepared(&format!("SELECT ? --{}", "x".repeat(SQL_BUDGET)));
        c.insert(huge.clone());
        assert_eq!(c.entries.len(), 1);
        assert!(c.get(&b.inner.sql).is_some());
        assert!(c.bytes <= SQL_BUDGET);
        c.clear();
        assert_eq!(c.bytes, 0);
        assert_eq!(huge.parameter_count(), 1);
    }
}
