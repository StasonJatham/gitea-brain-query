use crate::config::Include;

use super::*;

fn fixture(path: &Path, include: &Include, files: &[(&str, &str)]) -> Result<Snapshot> {
    let mut archive = tar::Builder::new(Vec::new());
    for (path, body) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(body.len() as u64);
        header.set_cksum();
        archive.append_data(&mut header, path, body.as_bytes())?;
    }
    let archive = archive.into_inner()?;
    let mut builder = Builder::new(path)?;
    builder.populate(
        &mut archive.as_slice(),
        false,
        include,
        "fixture",
        "revision",
        1,
    )?;
    builder.publish(path, "fixture", &Sqlite::default(), None)
}

fn matches(
    snapshot: &Snapshot,
    corpus: Corpus,
    filters: SearchFilters,
) -> Result<serde_json::Value> {
    let search = ("\"quartz\"".into(), 1, corpus, filters);
    Ok(serde_json::from_str(
        snapshot.search(search, None, deadline(500))?.get(),
    )?)
}

#[test]
fn indexed_knowledge_filters_run_before_the_limit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let include = Include {
        documents: vec!["guides".into()],
        document_metadata: Some("inventory.json".into()),
        max_file_bytes: 128,
        ..Include::default()
    };
    let snapshot = fixture(
        &temp.path().join("index.sqlite3"),
        &include,
        &[
            ("guides/topic/old.md", "# Quartz quartz quartz\n"),
            ("guides/topics/near.md", "# Quartz quartz\n"),
            ("guides/topic/new.md", "# Notes\nA quartz reference.\n"),
            ("guides/plain.md", "# Notes\nQuartz."),
            (
                "inventory.json",
                r#"{"documents":[
                {"path":"guides/topic/old.md","authority":"historical evidence"},
                {"path":"guides/topics/near.md","authority":"canonical"},
                {"path":"guides/topic/new.md","authority":"canonical guidance"},
                {"path":"guides/plain.md","authority":"unrecognized"}
            ]}"#,
            ),
        ],
    )?;
    let default = matches(&snapshot, Corpus::Docs, SearchFilters::default())?;
    assert_eq!(default[0]["path"], "guides/topic/old.md");
    assert_eq!(default[0]["authority"], "historical");
    let filtered = matches(
        &snapshot,
        Corpus::Docs,
        SearchFilters {
            path: Some("guides/topic".into()),
            authority: Some("current".into()),
            ..SearchFilters::default()
        },
    )?;
    assert_eq!(filtered[0]["path"], "guides/topic/new.md");
    assert_eq!(filtered[0]["authority"], "current");
    let unclassified = matches(
        &snapshot,
        Corpus::Docs,
        SearchFilters {
            path: Some("guides/plain.md".into()),
            authority: Some("unclassified".into()),
            ..SearchFilters::default()
        },
    )?;
    assert_eq!(unclassified[0]["path"], "guides/plain.md");
    Ok(())
}

#[test]
fn indexed_memory_filters_use_structured_fields() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let include = Include {
        documents: vec![],
        memory: vec!["memory".into()],
        ..Include::default()
    };
    let snapshot = fixture(
        &temp.path().join("index.sqlite3"),
        &include,
        &[
            (
                "memory/log.jsonl",
                concat!(
                    "{\"title\":\"Quartz quartz quartz\",\"status\":\"draft\",\"date\":\"2025-02-01\",\"target\":\"station-a\"}\n",
                    "{\"title\":\"Quartz quartz\",\"status\":\"accepted\",\"date\":\"2024-02-28\",\"target\":\"station-a\"}\n",
                    "{\"title\":\"Quartz notes\",\"status\":\"Accepted\",\"created_at\":\"2024-02-29T10:00:00Z\",\"scope\":{\"target\":{\"id\":\"station-a\"},\"targets\":[\"station-b\"]}}\n",
                    "{\"title\":\"Quartz quartz quartz quartz\",\"status\":\"accepted\",\"date\":\"2025-02-01\",\"summary\":\"station-a\"}\n"
                ),
            ),
            ("memory/plain.txt", "Quartz notes for station-a."),
        ],
    )?;
    for target in ["STATION-A", "station-b"] {
        let filtered = matches(
            &snapshot,
            Corpus::Memory,
            SearchFilters {
                path: Some("memory".into()),
                status: Some("accepted".into()),
                target: Some(target.into()),
                since: Some("2024-02-29".into()),
                ..SearchFilters::default()
            },
        )?;
        assert_eq!(filtered[0]["path"], "memory/log.jsonl");
        assert_eq!(filtered[0]["line"], 3);
        assert_eq!(filtered[0]["status"], "Accepted");
        assert_eq!(filtered[0]["date"], "2024-02-29");
        assert_eq!(
            filtered[0]["targets"],
            serde_json::json!(["station-a", "station-b"])
        );
    }
    assert!(valid_date("2000-02-29"));
    assert!(!valid_date("1900-02-29"));
    assert!(!valid_date("2024-02-30"));
    assert!(!valid_date("2024-０-1"));
    Ok(())
}

#[test]
fn excerpts_are_exact_and_limited_to_indexed_text() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let include = Include {
        documents: vec!["docs".into()],
        memory: vec!["memory".into()],
        systems: Some("catalog".into()),
        document_metadata: Some("inventory.json".into()),
        ..Include::default()
    };
    let oversized_line = "界".repeat(10_000);
    let snapshot = fixture(
        &temp.path().join("index.sqlite3"),
        &include,
        &[
            ("docs/a guide.md", "first\r\nsecond\r\nthird"),
            ("docs/long.md", &oversized_line),
            ("memory/plain.txt", "plain notes\n"),
            ("memory/raw.jsonl", "{\"summary\":\"raw record\"}\n"),
            ("catalog/system.yaml", "metadata: {id: sample}"),
            ("inventory.json", r#"{"documents":[]}"#),
            ("excluded.md", "hidden text"),
        ],
    )?;
    let web = Url::parse("https://example.com/fixture")?;
    let ReadLookup::Found(passage) = snapshot.read_document("docs/a guide.md", 2, 4, Some(&web))?
    else {
        anyhow::bail!("expected indexed source passage");
    };
    assert_eq!(passage.text, "second\r\nthird");
    assert_eq!(passage.start_line, 2);
    assert_eq!(passage.end_line, 3);
    assert_eq!(passage.total_lines, 3);
    assert!(passage.truncated);
    assert_eq!(
        passage.url.as_deref(),
        Some("https://example.com/fixture/src/commit/revision/docs/a%20guide.md#L2-L3")
    );
    let ReadLookup::Found(passage) = snapshot.read_document("docs/long.md", 1, 1, None)? else {
        anyhow::bail!("expected bounded source passage");
    };
    assert!(passage.truncated);
    assert_eq!(passage.text.len(), 16_383);
    assert_eq!(passage.text, oversized_line[..16_383]);
    let ReadLookup::Found(passage) = snapshot.read_document("memory/plain.txt", 1, 1, None)? else {
        anyhow::bail!("expected plain text memory");
    };
    assert_eq!(passage.text, "plain notes\n");
    assert!(!passage.truncated);
    assert!(matches!(
        snapshot.read_document("memory/plain.txt", 2, 2, None)?,
        ReadLookup::Range
    ));
    for excluded in [
        "memory/raw.jsonl",
        "catalog/system.yaml",
        "inventory.json",
        "excluded.md",
        "docs",
        "../excluded.md",
    ] {
        assert!(
            matches!(
                snapshot.read_document(excluded, 1, 1, None)?,
                ReadLookup::Missing
            ),
            "{excluded}"
        );
    }
    Ok(())
}

#[test]
fn search_terms_are_quoted_and_canonicalized() {
    assert_eq!(
        search_terms("Cluster SERVICE"),
        Some("\"cluster\" AND \"service\"".into())
    );
    assert_eq!(
        search_terms("port\"forward"),
        Some("\"port\"\"forward\"".into())
    );
    assert_eq!(search_terms("* - ,"), None);
}

#[test]
fn idle_hot_entries_are_evicted() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("index.sqlite3");
    let include = Include {
        documents: vec!["guide.md".into()],
        ..Include::default()
    };
    let snapshot = fixture(&path, &include, &[("guide.md", "cache fixture")])?;
    let cache = snapshot
        .search_cache
        .as_ref()
        .context("missing search cache")?;
    let old = ("old".to_owned(), 5, Corpus::Docs, SearchFilters::default());
    let fresh = (
        "fresh".to_owned(),
        5,
        Corpus::Docs,
        SearchFilters::default(),
    );
    {
        let mut cache = cache.lock().expect("lock test cache");
        cache.put(
            old.clone(),
            HotResult {
                response: Arc::from(to_raw_value(&Vec::<u8>::new())?),
                touched: Instant::now()
                    - Duration::from_secs(Sqlite::default().hot_cache_seconds + 1),
            },
        );
        cache.put(
            fresh.clone(),
            HotResult {
                response: Arc::from(to_raw_value(&Vec::<u8>::new())?),
                touched: Instant::now(),
            },
        );
    }
    snapshot.evict_idle_results();
    assert!(snapshot.cached(&old).is_none());
    assert!(snapshot.cached(&fresh).is_some());
    Ok(())
}
