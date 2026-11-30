//! The picker's suggested view ranks by where things happened (`RankingContext::local`); typed prefixes do not.
//! Every case runs the database scan and the in-memory index and demands the same order.

use smcli_core::config::CaptureFilter;
use smcli_core::history::{CapturedHistory, NewRun, Suggestion, user_name};
use smcli_core::ranking::RankingContext;
use smcli_core::suggestion_index::SuggestionIndex;

const NOW: f64 = 1_700_000_000.0;

struct Case {
    _temp: tempfile::TempDir,
    history: CapturedHistory,
}

impl Case {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let history = CapturedHistory::new(temp.path().join("history.db"));
        Self {
            _temp: temp,
            history,
        }
    }

    /// `(command, directory, exit code, session)` in time order, one second apart.
    fn runs(&self, rows: &[(&str, &str, i64, &str)]) {
        let db = self.history.open_connection().unwrap();
        for (n, (command, directory, exit, session)) in rows.iter().enumerate() {
            let mut run = NewRun::new(command, "zsh", directory, *exit);
            run.started_at = Some(NOW - 1000.0 + n as f64);
            run.session = session;
            self.history.append(&run, "", Some(&db)).unwrap();
        }
    }

    fn pick(&self, command: &str, directory: &str) {
        let db = self.history.open_connection().unwrap();
        self.history
            .record_pick(
                "",
                command,
                "suggest",
                directory,
                &CaptureFilter::standard(),
                NOW - 10.0,
                &db,
            )
            .unwrap();
    }

    /// Scan and index results for `prefix`; asserts they list the same commands in the same order.
    fn rank(
        &self,
        here: &str,
        prefix: &str,
        limit: usize,
        context: Option<&RankingContext>,
    ) -> Vec<Suggestion> {
        let db = self.history.open_connection().unwrap();
        let scan = self
            .history
            .suggestions(&user_name(), here, prefix, limit, NOW, context)
            .unwrap();
        let index = SuggestionIndex::new(
            self.history.runs(&user_name(), &db).unwrap(),
            self.history.picks(100, &db).unwrap(),
        )
        .suggestions_at(here, prefix, limit, NOW, context);
        let names = |v: &[Suggestion]| v.iter().map(|s| s.command.clone()).collect::<Vec<_>>();
        assert_eq!(names(&scan), names(&index), "scan and index disagree");
        scan
    }
}

fn local() -> RankingContext {
    RankingContext {
        local: true,
        ..Default::default()
    }
}

fn position(found: &[Suggestion], command: &str) -> usize {
    found
        .iter()
        .position(|s| s.command == command)
        .unwrap_or_else(|| panic!("{command} missing"))
}

#[test]
fn suggested_local_beats_global_habit() {
    let case = Case::new();
    let mut rows = vec![("far", "/elsewhere", 0, "f"); 100];
    rows.push(("near", "/here", 0, "n"));
    case.runs(&rows);
    assert_eq!(
        case.rank("/here", "", 10, Some(&local()))[0].command,
        "near"
    );
}

#[test]
fn suggested_typed_prefix_keeps_the_global_habit() {
    let case = Case::new();
    let mut rows = vec![("far", "/elsewhere", 0, "f"); 100];
    rows.push(("near", "/here", 0, "n"));
    case.runs(&rows);
    for context in [None, Some(RankingContext::default())] {
        let found = case.rank("/here", "", 10, context.as_ref());
        assert_eq!(found[0].command, "far");
        assert!(
            found
                .iter()
                .all(|s| s.why.as_deref() != Some(&["used elsewhere".to_string()][..]))
        );
    }
}

#[test]
fn suggested_elsewhere_runs_count_little() {
    let case = Case::new();
    let mut rows = vec![("far", "/elsewhere", 0, "f"); 20];
    rows.extend([("far", "/here", 0, "f"); 3]);
    rows.extend([("near", "/here", 0, "n"); 5]);
    case.runs(&rows);
    assert_eq!(
        case.rank("/here", "", 10, Some(&local()))[0].command,
        "near"
    );
}

#[test]
fn suggested_more_than_the_limit_of_local_commands_are_all_kept_and_elsewhere_is_labelled() {
    let case = Case::new();
    let names: Vec<String> = (0..60).map(|n| format!("local {n}")).collect();
    let mut rows: Vec<(&str, &str, i64, &str)> = names
        .iter()
        .map(|n| (n.as_str(), "/here", 0, "l"))
        .collect();
    rows.extend([("busy far", "/elsewhere", 0, "b"); 50]);
    case.runs(&rows);
    let found = case.rank("/here", "", 50, Some(&local()));
    assert_eq!(found.len(), 60);
    assert!(found.iter().all(|s| s.command.starts_with("local")));
    let found = case.rank("/here", "busy", 50, Some(&local()));
    assert_eq!(
        found[0].why.as_deref(),
        Some(&["used elsewhere".to_string()][..])
    );
}

#[test]
fn suggested_project_beats_elsewhere() {
    let case = Case::new();
    let mut rows = vec![("far", "/elsewhere", 0, "f"); 10];
    rows.push(("proj", "/proj/other", 0, "p"));
    case.runs(&rows);
    let context = RankingContext {
        project_root: Some("/proj".into()),
        local: true,
        ..Default::default()
    };
    assert_eq!(
        case.rank("/proj/sub", "", 10, Some(&context))[0].command,
        "proj"
    );
}

#[test]
fn suggested_followup_here_beats_followup_elsewhere() {
    let case = Case::new();
    let mut rows = vec![];
    for _ in 0..3 {
        rows.extend([("prev", "/here", 0, "a"), ("aaa", "/here", 0, "a")]);
    }
    for _ in 0..3 {
        rows.extend([
            ("prev", "/elsewhere", 0, "b"),
            ("bbb", "/elsewhere", 0, "b"),
        ]);
    }
    rows.extend([("bbb", "/here", 0, "c"); 3]);
    rows.push(("prev", "/here", 0, "cur"));
    case.runs(&rows);
    let context = RankingContext {
        session: Some("cur".into()),
        local: true,
        ..Default::default()
    };
    let found = case.rank("/here", "", 10, Some(&context));
    assert!(position(&found, "aaa") < position(&found, "bbb"));
}

#[test]
fn suggested_pick_here_beats_pick_elsewhere() {
    let case = Case::new();
    // "bbb" ran last, so only the picks can put "aaa" ahead.
    case.runs(&[("aaa", "/here", 0, "a"), ("bbb", "/here", 0, "b")]);
    case.pick("aaa", "/here");
    case.pick("bbb", "/elsewhere");
    let found = case.rank("/here", "", 10, Some(&local()));
    assert!(position(&found, "aaa") < position(&found, "bbb"));
}

#[test]
fn suggested_failed_last_here_is_demoted_but_present_and_keeps_its_tier() {
    let case = Case::new();
    let mut rows = vec![("bad", "/here", 0, "b"); 3];
    rows.push(("bad", "/here", 2, "b"));
    rows.extend([("ok", "/here", 0, "o"); 3]);
    rows.push(("ok", "/elsewhere", 2, "o"));
    case.runs(&rows);
    let found = case.rank("/here", "", 10, Some(&local()));
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].command, "ok");
    assert_eq!(found[1].command, "bad");
    // Typed prefixes ignore the failure here: the longer history wins as before.
    assert_eq!(case.rank("/here", "", 10, None)[0].command, "bad");
}
