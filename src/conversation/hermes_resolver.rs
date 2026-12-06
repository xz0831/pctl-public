use anyhow::{Result, ensure};
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    pub(super) tip: String,
    pub(super) active: bool,
    pub(super) segments: Vec<Segment>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(super) struct Segment {
    pub(super) id: String,
    pub(super) revision: i64,
    pub(super) rewind: i64,
    pub(super) active_count: i64,
    pub(super) max_id: i64,
    pub(super) generation: Option<i64>,
}

#[derive(Deserialize)]
struct Row {
    tip: String,
    tip_active: i64,
    #[serde(flatten)]
    segment: Segment,
}

pub(super) fn probe(
    requested: &str,
    mut query: impl FnMut(&str) -> Result<String>,
) -> Result<Option<Stamp>> {
    if !crate::find::transcripts::valid_id(requested) {
        return Ok(None);
    }
    let numbered = format!("{} #%", requested.replace('_', "\\_"));
    let child_config =
        "CASE WHEN json_valid(child.model_config) THEN child.model_config ELSE json_object() END";
    let ancestor_config =
        "CASE WHEN json_valid(c.model_config) THEN c.model_config ELSE json_object() END";
    // The forward resolver rejects marker presence; native resume's backward walk binds markers
    // to the actual parent because continuations can inherit an older ancestor's model_config.
    let statement = format!(
        r#"
WITH RECURSIVE chosen(id) AS (
 SELECT id FROM sessions
 WHERE id='{requested}' OR title='{requested}' OR title LIKE '{numbered}' ESCAPE '\'
 ORDER BY CASE WHEN id='{requested}' THEN 0
               WHEN title LIKE '{numbered}' ESCAPE '\' THEN 1 ELSE 2 END,
          started_at DESC
 LIMIT 1
), forward(id,depth,visited) AS (
 SELECT s.id,0,','||hex(s.id)||',' FROM chosen JOIN sessions s ON s.id=chosen.id
 WHERE s.source IN ('cli','local','tui')
 UNION ALL
 SELECT child.id,f.depth+1,f.visited||hex(child.id)||','
 FROM forward f JOIN sessions child ON child.id=(
  SELECT child.id FROM sessions parent JOIN sessions child ON child.parent_session_id=parent.id
  WHERE parent.id=f.id AND parent.end_reason='compression'
   AND json_extract({child_config},'$._branched_from') IS NULL
   AND json_extract({child_config},'$._delegate_from') IS NULL
   AND json_extract({child_config},'$._reset_from') IS NULL
   AND COALESCE(child.source,'')<>'tool'
  ORDER BY CASE WHEN child.end_reason='compression' THEN 0 WHEN child.ended_at IS NULL THEN 1 ELSE 2 END,
   COALESCE((SELECT MAX(v) FROM (
       SELECT child.last_activity_at AS v UNION ALL
       SELECT (SELECT m.timestamp FROM messages m INDEXED BY idx_messages_session
               WHERE m.session_id=child.id AND m.timestamp BETWEEN 0 AND 4200000000
               ORDER BY m.timestamp DESC LIMIT 1)) WHERE v BETWEEN 0 AND 4200000000),
       (SELECT child.started_at WHERE child.started_at BETWEEN 0 AND 4200000000)) DESC,
   child.started_at DESC,child.id DESC LIMIT 1
 )
 WHERE f.depth<1000 AND instr(f.visited,','||hex(child.id)||',')=0
), tip(id) AS (
 SELECT id FROM forward ORDER BY depth DESC LIMIT 1
), lineage(id,depth,visited) AS (
 SELECT s.id,0,','||hex(s.id)||',' FROM tip JOIN sessions s ON s.id=tip.id
 WHERE s.source IN ('cli','local','tui')
 UNION ALL
 SELECT p.id,l.depth+1,l.visited||hex(p.id)||','
 FROM lineage l JOIN sessions c ON c.id=l.id JOIN sessions p ON p.id=c.parent_session_id
 WHERE l.depth<99 AND instr(l.visited,','||hex(p.id)||',')=0
  AND p.end_reason='compression' AND p.source IN ('cli','local','tui')
  AND COALESCE(json_extract({ancestor_config},'$._branched_from'),'')<>p.id
  AND COALESCE(json_extract({ancestor_config},'$._delegate_from'),'')<>p.id
  AND COALESCE(json_extract({ancestor_config},'$._reset_from'),'')<>p.id
)
SELECT json_object('tip',(SELECT id FROM tip),
 'tip_active',(SELECT ended_at IS NULL FROM sessions WHERE id=(SELECT id FROM tip)),'id',s.id,
 'revision',COALESCE(s.transcript_revision,0),'rewind',COALESCE(s.rewind_count,0),
 'active_count',COALESCE(s.message_count,0),
 'max_id',COALESCE((SELECT m.id FROM messages m INDEXED BY idx_messages_session_id
                    WHERE m.session_id=s.id ORDER BY m.id DESC LIMIT 1),0),
 'generation',(SELECT generation FROM conversation_generations
               WHERE source=s.source AND session_key=s.session_key))
FROM lineage l JOIN sessions s ON s.id=l.id ORDER BY l.depth DESC;
"#
    );
    let mut stamp: Option<Stamp> = None;
    for line in query(&statement)?.lines().filter(|line| !line.is_empty()) {
        let row: Row = serde_json::from_str(line)?;
        ensure!(
            crate::find::transcripts::valid_id(&row.tip)
                && crate::find::transcripts::valid_id(&row.segment.id),
            "Hermes store has an invalid conversation identity"
        );
        let current = stamp.get_or_insert_with(|| Stamp {
            tip: row.tip.clone(),
            active: row.tip_active == 1,
            segments: Vec::new(),
        });
        ensure!(
            current.tip == row.tip && current.active == (row.tip_active == 1),
            "Hermes store returned conflicting conversation identities"
        );
        current.segments.push(row.segment);
    }
    Ok(stamp)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    fn database() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("state.db");
        sql(
            &db,
            &format!(
                "{}\nCREATE INDEX IF NOT EXISTS idx_messages_session_id ON messages(session_id,id);\nCREATE INDEX IF NOT EXISTS idx_messages_session ON messages(session_id,timestamp);\nCREATE INDEX IF NOT EXISTS idx_sessions_parent ON sessions(parent_session_id);\nCREATE UNIQUE INDEX IF NOT EXISTS idx_sessions_title_unique ON sessions(title) WHERE title IS NOT NULL;",
                include_str!("../../tests/fixtures/hermes/schema.sql")
            ),
        );
        (root, db)
    }

    fn sql(db: &Path, query: &str) -> String {
        let output = crate::child_command("sqlite3")
            .arg(db)
            .arg(query)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn displayed(db: &Path, title: &str) -> Vec<String> {
        let argv = vec![
            "env".into(),
            format!("HERMES_HOME={}", db.parent().unwrap().display()),
            "hermes".into(),
            "chat".into(),
        ];
        super::super::read("hermes", Some(title), "/work", &argv)
            .unwrap()
            .unwrap()
            .into_iter()
            .flat_map(|raw| raw.parts)
            .filter_map(|part| match part {
                super::super::Part::Text(text) => Some(text),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn reader_follows_the_newest_numbered_title() {
        let (_root, db) = database();
        sql(
            &db,
            "INSERT INTO sessions(id,source,title,started_at) VALUES('old','cli','pctl-branch',1),('new','cli','pctl-branch #2',2);\nINSERT INTO messages(session_id,role,content,timestamp) VALUES('old','user','Before branch',1),('new','user','After branch',2);",
        );
        assert_eq!(displayed(&db, "pctl-branch"), ["After branch"]);
    }

    #[test]
    fn reader_prefers_an_exact_id_over_a_colliding_title() {
        let (_root, db) = database();
        sql(
            &db,
            "INSERT INTO sessions(id,source,title,started_at) VALUES('pctl-collision','cli','Different title',1),('other','cli','pctl-collision',2);\nINSERT INTO messages(session_id,role,content,timestamp) VALUES('pctl-collision','user','Exact ID',1),('other','user','Title collision',2);",
        );
        assert_eq!(displayed(&db, "pctl-collision"), ["Exact ID"]);
    }

    fn selected(db: &Path, requested: &str) -> Option<super::Stamp> {
        super::probe(requested, |query| super::super::sqlite(db, query)).unwrap()
    }

    #[test]
    fn numbered_titles_use_recency_and_a_literal_prefix() {
        let (_root, db) = database();
        sql(
            &db,
            "INSERT INTO sessions(id,source,title,started_at) VALUES('root','cli','pctl_native',1),('early','cli','pctl_native #99',2),('latest','cli','pctl_native #2',3),('wildcard','cli','pctlXnative #100',100);",
        );
        assert_eq!(selected(&db, "pctl_native").unwrap().tip, "latest");
    }

    #[test]
    fn exact_id_wins_and_foreign_exact_id_never_falls_back() {
        let (_root, db) = database();
        sql(
            &db,
            "INSERT INTO sessions(id,source,title,started_at) VALUES('pctl-collision','cli','Different title',1),('other','cli','pctl-collision',2),('numbered','cli','pctl-collision #2',3);",
        );
        assert_eq!(
            selected(&db, "pctl-collision").unwrap().tip,
            "pctl-collision"
        );
        sql(
            &db,
            "UPDATE sessions SET source='discord' WHERE id='pctl-collision';",
        );
        assert_eq!(selected(&db, "pctl-collision"), None);
        assert_eq!(selected(&db, "missing"), None);
    }

    #[test]
    fn compression_tip_ranks_continuations_and_rejects_forks() {
        let (_root, db) = database();
        sql(&db, "INSERT INTO sessions(id,source,title,started_at,end_reason,parent_session_id,model_config,ended_at) VALUES
          ('root','cli','pctl-chain',1,'compression',NULL,NULL,2),
          ('stale','cli',NULL,90,'ws_orphan_reap','root',NULL,91),
          ('live','cli',NULL,80,NULL,'root',NULL,NULL),
          ('mid','cli',NULL,3,'compression','root',NULL,4),
          ('tip','local',NULL,5,NULL,'mid',NULL,NULL),
          ('branch','cli',NULL,100,NULL,'root','{\"_branched_from\":\"root\"}',NULL),
          ('delegate','cli',NULL,101,NULL,'root','{\"_delegate_from\":\"root\"}',NULL),
          ('reset','cli',NULL,102,NULL,'root','{\"_reset_from\":\"root\"}',NULL),
          ('tool','tool',NULL,103,NULL,'root',NULL,NULL);");
        let stamp = selected(&db, "pctl-chain").unwrap();
        assert_eq!(stamp.tip, "tip");
        assert_eq!(
            stamp
                .segments
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["root", "mid", "tip"]
        );
    }

    #[test]
    fn compression_sibling_recency_uses_fresh_messages_and_valid_epochs() {
        let (_root, db) = database();
        sql(&db, "INSERT INTO sessions(id,source,title,started_at,end_reason,parent_session_id,last_activity_at) VALUES
          ('root','cli','pctl-recency',1,'compression',NULL,NULL),
          ('heartbeat','cli',NULL,100,NULL,'root',500),
          ('message','cli',NULL,200,NULL,'root',10),
          ('invalid','cli',NULL,20,NULL,'root',5e246);
          INSERT INTO messages(session_id,role,content,timestamp) VALUES('message','user','Fresh message',600),('invalid','user','Invalid epoch',5e246);");
        assert_eq!(selected(&db, "pctl-recency").unwrap().tip, "message");
    }

    #[test]
    fn backward_lineage_binds_inherited_fork_markers_to_the_actual_parent() {
        let (_root, db) = database();
        sql(
            &db,
            "INSERT INTO sessions(id,source,started_at,end_reason,parent_session_id,model_config) VALUES('parent','cli',1,'compression',NULL,NULL),('child','tui',2,NULL,'parent','{\"_branched_from\":\"older-ancestor\"}');",
        );
        assert_eq!(selected(&db, "child").unwrap().segments.len(), 2);
        for marker in ["_branched_from", "_delegate_from", "_reset_from"] {
            sql(
                &db,
                &format!(
                    "UPDATE sessions SET model_config='{{\"{marker}\":\"parent\"}}' WHERE id='child';"
                ),
            );
            let stamp = selected(&db, "child").unwrap();
            assert_eq!(stamp.segments.len(), 1);
            assert_eq!(stamp.segments[0].id, "child");
        }
    }

    #[test]
    fn forward_marker_presence_matches_the_native_resolver() {
        let (_root, db) = database();
        sql(
            &db,
            "INSERT INTO sessions(id,source,title,started_at,end_reason,parent_session_id,model_config) VALUES('parent','cli','pctl-marker',1,'compression',NULL,NULL),('inherited','cli',NULL,2,NULL,'parent','{\"_branched_from\":\"older-ancestor\"}');",
        );
        assert_eq!(selected(&db, "pctl-marker").unwrap().tip, "parent");
    }

    #[test]
    fn cycles_are_bounded_and_forward_resolution_outlasts_the_ancestor_window() {
        let (_root, db) = database();
        sql(
            &db,
            "INSERT INTO sessions(id,source,started_at,end_reason,parent_session_id) VALUES('a','cli',1,'compression','b'),('b','cli',2,'compression','a');",
        );
        let cycle = selected(&db, "a").unwrap();
        assert_eq!(cycle.tip, "b");
        assert_eq!(cycle.segments.len(), 2);
        let mut rows = String::from(
            "INSERT INTO sessions(id,source,started_at,end_reason,parent_session_id) VALUES",
        );
        for n in 0..=110 {
            if n != 0 {
                rows.push(',');
            }
            let parent = if n == 0 {
                "NULL".to_string()
            } else {
                format!("'chain-{}'", n - 1)
            };
            rows.push_str(&format!("('chain-{n}','cli',{n},'compression',{parent})"));
        }
        sql(&db, &rows);
        let chain = selected(&db, "chain-0").unwrap();
        assert_eq!(chain.tip, "chain-110");
        assert_eq!(chain.segments.len(), 100);
        assert_eq!(chain.segments.first().unwrap().id, "chain-11");
    }

    #[test]
    fn probe_uses_indexed_session_metadata_and_ignores_discord_appends() {
        let (_root, db) = database();
        sql(&db, "INSERT INTO sessions(id,source,title,started_at,transcript_revision,rewind_count,message_count,session_key) VALUES('selected','cli','pctl-probe',1,7,2,3,'private-key'),('foreign','discord','Other',1,0,0,0,NULL);
          INSERT INTO conversation_generations(source,session_key,generation) VALUES('cli','private-key',4);
          INSERT INTO messages(id,session_id,role,content,timestamp) VALUES(10,'selected','user','Selected',1);");
        let mut calls = 0;
        let before = super::probe("pctl-probe", |query| {
            calls += 1;
            assert!(!query.contains("m.content"));
            assert!(query.contains("WHERE m.session_id=s.id ORDER BY m.id DESC LIMIT 1"));
            let plan = sql(&db, &format!("EXPLAIN QUERY PLAN {query}"));
            assert!(!plan.contains("SCAN m"), "{plan}");
            assert!(plan.contains("idx_messages_session_id"), "{plan}");
            super::super::sqlite(&db, query)
        })
        .unwrap()
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(
            before.segments,
            [super::Segment {
                id: "selected".into(),
                revision: 7,
                rewind: 2,
                active_count: 3,
                max_id: 10,
                generation: Some(4)
            }]
        );
        sql(
            &db,
            "INSERT INTO messages(session_id,role,content,timestamp) VALUES('foreign','user','Discord append',2); UPDATE sessions SET transcript_revision=1,message_count=1 WHERE id='foreign';",
        );
        assert_eq!(selected(&db, "pctl-probe").unwrap(), before);
    }

    #[test]
    fn invalid_request_never_reaches_sqlite() {
        assert_eq!(
            super::probe("invalid'identity", |_| panic!("invalid id queried")).unwrap(),
            None
        );
    }
}
