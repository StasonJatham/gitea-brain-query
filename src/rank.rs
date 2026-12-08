use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    mem::size_of,
    time::Instant,
};

use anyhow::Result;
use rusqlite::Connection;

#[derive(Default)]
pub struct TermScores {
    terms: HashMap<String, Box<[f64]>>,
}

pub struct CandidateRows {
    pub rowids: Vec<i64>,
    pub rescore: bool,
}

// BM25 is additive over independent FTS5 phrases. SQLite supplies the weighted
// score for each single-token phrase. Every other expression uses native ranking.
impl TermScores {
    pub fn load(connection: &Connection, budget_mib: usize) -> Result<Self> {
        const MAX_TERMS: usize = 32;
        let mut terms = HashMap::new();
        if budget_mib == 0 {
            return Ok(Self { terms });
        }
        let max_rowid =
            connection.query_row("SELECT coalesce(max(rowid), 0) FROM docs", [], |row| {
                row.get::<_, i64>(0)
            })?;
        let Ok(slots) = usize::try_from(max_rowid.saturating_add(1)) else {
            return Ok(Self { terms });
        };
        if slots < 1024 {
            return Ok(Self { terms });
        }
        let possible = (budget_mib * 1024 * 1024 / size_of::<f64>() / slots).min(MAX_TERMS);
        if possible == 0 {
            return Ok(Self { terms });
        }
        connection.execute_batch(
            "CREATE VIRTUAL TABLE temp.term_vocabulary USING fts5vocab(main, docs, row)",
        )?;
        let mut statement = connection.prepare(
            "SELECT term FROM term_vocabulary WHERE doc >= ? ORDER BY doc DESC, term LIMIT 64",
        )?;
        let tokens = statement.query_map([max_rowid / 8], |row| row.get::<_, String>(0))?;
        let mut scores = connection
            .prepare("SELECT rowid, bm25(docs, 5.0, 3.0, 1.0) FROM docs WHERE docs MATCH ?")?;
        for token in tokens {
            let token = token?;
            if !simple_token(&token) {
                continue;
            }
            let mut rows = scores.query([format!("\"{token}\"")])?;
            let mut table = vec![0.0; slots].into_boxed_slice();
            while let Some(row) = rows.next()? {
                let rowid: u32 = row.get(0)?;
                if let Some(slot) = table.get_mut(rowid as usize) {
                    *slot = row.get(1)?;
                }
            }
            terms.insert(token, table);
            if terms.len() == possible {
                break;
            }
        }
        drop(scores);
        drop(statement);
        connection.execute_batch("DROP TABLE temp.term_vocabulary")?;
        Ok(Self { terms })
    }

    pub fn top(&self, query: &str, limit: u8, deadline: Instant) -> Option<CandidateRows> {
        if self.terms.is_empty() {
            return None;
        }
        let mut terms = [&[][..]; 12];
        let mut count = 0;
        for (i, phrase) in query.split(" AND ").enumerate() {
            let token = phrase.strip_prefix('"')?.strip_suffix('"')?;
            *terms.get_mut(i)? = self.terms.get(token)?.as_ref();
            count += 1;
        }
        let (&first, rest) = terms[..count].split_first()?;
        let limit = usize::from(limit);
        let keep = limit + 16;
        let mut best = BinaryHeap::with_capacity(keep);
        for (rowid, &first_score) in first.iter().enumerate() {
            if rowid & 1023 == 0 && Instant::now() >= deadline {
                return None;
            }
            if first_score == 0.0 {
                continue;
            }
            let mut score = first_score;
            for table in rest {
                let contribution = table[rowid];
                if contribution == 0.0 {
                    score = 0.0;
                    break;
                }
                score += contribution;
            }
            if score == 0.0 {
                continue;
            }
            let hit = Ranked { score, rowid };
            if best.len() < keep {
                best.push(hit);
            } else if let Some(mut worst) = best.peek_mut()
                && hit < *worst
            {
                *worst = hit;
            }
        }
        let sorted = best.into_sorted_vec();
        // Native builds may fuse a multiply/add while our cached term scores
        // were rounded separately. Retain every candidate near the cutoff and
        // let SQLite resolve near ties with its own floating-point behavior.
        let top = sorted.len().min(limit);
        let mut count_to_score = top;
        let mut rescore = false;
        if count > 1 && top != 0 {
            let cutoff = sorted[top - 1].score;
            let spare = &sorted[top..];
            let ties = spare
                .iter()
                .take_while(|hit| near(cutoff, hit.score))
                .count();
            if sorted.len() == keep && spare.len() == ties {
                return None;
            }
            count_to_score += ties;
            rescore = ties > 0
                || sorted[..top]
                    .windows(2)
                    .any(|pair| near(pair[0].score, pair[1].score));
        }
        let rowids = sorted
            .into_iter()
            .take(count_to_score)
            .map(|hit| hit.rowid as i64)
            .collect();
        Some(CandidateRows { rowids, rescore })
    }
}

fn near(a: f64, b: f64) -> bool {
    (a - b).abs() <= 64.0 * f64::EPSILON * a.abs().max(b.abs())
}

fn simple_token(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

struct Ranked {
    score: f64,
    rowid: usize,
}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Ranked {}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then(self.rowid.cmp(&other.rowid))
    }
}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn ambiguous_cutoff_uses_native_ranking() {
        let terms = TermScores {
            terms: HashMap::from([
                ("alpha".into(), Box::from([0.0, -0.5, -0.25])),
                ("beta".into(), Box::from([0.0, -0.25, -0.5])),
            ]),
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let candidates = terms
            .top("\"alpha\" AND \"beta\"", 1, deadline)
            .expect("short ambiguous cutoff");
        assert!(candidates.rescore);
        assert_eq!(candidates.rowids, vec![1, 2]);
        let exact = terms
            .top("\"alpha\"", 1, deadline)
            .expect("single-token order");
        assert!(!exact.rescore);
        assert_eq!(exact.rowids, vec![1]);
    }

    #[test]
    fn precomputed_order_matches_native_weighted_bm25() -> Result<()> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch("CREATE VIRTUAL TABLE docs USING fts5(title, path, body)")?;
        let mut insert = connection.prepare("INSERT INTO docs VALUES (?, ?, ?)")?;
        for i in 0..1100 {
            let title = if i % 2 == 0 { "alpha" } else { "beta" };
            let body = match i % 3 {
                0 => "alpha beta beta step",
                1 => "beta alpha step",
                _ => "alpha alpha beta step step",
            };
            insert.execute([title, "filename", body])?;
        }
        let cached = TermScores::load(&connection, 1)?;
        let mut native = connection.prepare(
            "SELECT rowid FROM docs WHERE docs MATCH ?1 ORDER BY bm25(docs, 5, 3, 1), rowid LIMIT ?2",
        )?;
        for query in [
            "\"alpha\"",
            "\"alpha\" AND \"beta\"",
            "\"beta\" AND \"alpha\"",
            "\"alpha\" AND \"alpha\"",
        ] {
            for limit in [1, 5, 20] {
                let expected = native
                    .query_map(rusqlite::params![query, limit], |row| row.get::<_, i64>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let actual = cached.top(query, limit, Instant::now() + Duration::from_secs(1));
                if query == "\"alpha\"" {
                    assert_eq!(actual.map(|candidates| candidates.rowids), Some(expected));
                } else if let Some(actual) = actual.filter(|candidates| !candidates.rescore) {
                    assert_eq!(actual.rowids, expected);
                }
            }
        }
        assert!(
            cached
                .top("\"beta-alpha\"", 5, Instant::now() + Duration::from_secs(1))
                .is_none()
        );
        Ok(())
    }
}
