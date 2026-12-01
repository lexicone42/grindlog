//! The site scripts' decisions that a wrong answer makes public: which
//! full-run pages exist (a game page links only those) and which published
//! pages deploy-site.sh would delete from the bucket. Each test drives the
//! real script with bash and jq, and a stand-in `aws` that answers a
//! listing from a key file, logs every `s3 rm`, and refuses anything else.
//! They skip, saying so, where bash or jq is missing (CI has both).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn have(tool: &str) -> bool {
    let ok = Command::new(tool)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        eprintln!("{tool} not installed; skipping");
    }
    ok
}

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn run_slugs(report: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report.json");
    fs::write(&file, report).unwrap();
    let out = Command::new("jq")
        .arg("-c")
        .arg("-f")
        .arg(repo().join("scripts/big20-run-slugs.jq"))
        .arg(&file)
        .output()
        .expect("jq runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).expect("a list");
    v.iter()
        .map(|e| e["slug"].as_str().unwrap().to_string())
        .collect()
}

/// The full-run slugs build-site.sh renders and a game page links: the
/// day, then "-2" for a second run that day, in time order whatever order
/// the report lists them in; none without a race block.
#[test]
fn full_run_pages_are_named_by_day_in_time_order() {
    if !have("jq") {
        return;
    }
    let report = r#"{"big20":{"run_throughs":[
        {"day":"2026-09-17","started_at_ms":3000},
        {"day":"2026-09-18","started_at_ms":5000},
        {"day":"2026-09-17","started_at_ms":1000}]}}"#;
    assert_eq!(
        run_slugs(report),
        ["2026-09-17", "2026-09-17-2", "2026-09-18"]
    );
    assert!(run_slugs(r#"{"big20":null}"#).is_empty());
}

/// A scratch copy of the repo's deploy script, a site/ holding only what a
/// test puts there, and the stand-in aws.
struct Deploy {
    dir: tempfile::TempDir,
}

impl Deploy {
    fn new(bucket_keys: &[&str]) -> Deploy {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("scripts")).unwrap();
        fs::create_dir_all(d.join("site")).unwrap();
        fs::create_dir_all(d.join("bin")).unwrap();
        fs::copy(
            repo().join("scripts/deploy-site.sh"),
            d.join("scripts/deploy-site.sh"),
        )
        .unwrap();
        fs::write(d.join("keys.txt"), bucket_keys.join("\n") + "\n").unwrap();
        let aws = format!(
            r#"#!/usr/bin/env bash
d={d}
if [ "$1 $2" = "s3api list-objects-v2" ]; then
  while [ $# -gt 0 ]; do [ "$1" = --prefix ] && p=$2; shift; done
  grep -F -- "$p" "$d/keys.txt" | awk -v p="$p" 'index($0, p) == 1' \
    | jq -R . | jq -s '{{Contents: map({{Key: .}})}}'
elif [ "$1 $2" = "s3 rm" ]; then
  echo "$3" >> "$d/rm.log"
else
  echo "refused: aws $*" >&2; exit 3
fi
"#,
            d = d.display()
        );
        let p = d.join("bin/aws");
        fs::write(&p, aws).unwrap();
        Command::new("chmod").arg("+x").arg(&p).status().unwrap();
        Deploy { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn list(&self, keys: &[String]) {
        fs::write(
            self.path().join("site/generated-pages.txt"),
            keys.join("\n") + "\n",
        )
        .unwrap();
    }

    fn prune(&self, live: bool) -> Output {
        let path = format!(
            "{}:{}",
            self.path().join("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut c = Command::new("bash");
        c.arg(self.path().join("scripts/deploy-site.sh"))
            .arg("--prune-only")
            .env("PATH", path)
            .env_remove("NG_PRUNE_FORCE")
            .env_remove("NG_PRUNE_PAGES");
        if live {
            c.env("NG_PRUNE_PAGES", "1");
        }
        c.output().unwrap()
    }

    fn removed(&self) -> Vec<String> {
        fs::read_to_string(self.path().join("rm.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

/// Orphans come from the build's page list, never from site/'s directories:
/// another deploy's build may have emptied those this very second. Here
/// site/game/ does not exist at all, and only the one page the list does
/// not name is deleted; api/, the game index and other key shapes are
/// never candidates.
#[test]
fn prune_reads_the_page_list_not_a_half_built_tree() {
    if !have("bash") || !have("jq") {
        return;
    }
    let d = Deploy::new(&[
        "game/a/index.html",
        "game/b/index.html",
        "game/index.html",
        "game/a/cover.png",
        "api/v1/days/2026-11-24.json",
        "big20/runs/2026-10-10/index.html",
        "big20/runs/2026-11-24/index.html",
        "big20/runs/index.html",
    ]);
    d.list(&[
        "big20/runs/2026-10-10/index.html".into(),
        "game/a/index.html".into(),
    ]);
    let o = d.prune(true);
    assert!(o.status.success(), "{}", text(&o));
    assert!(!text(&o).contains("!!!"), "{}", text(&o));
    assert_eq!(
        d.removed(),
        [
            "s3://ng.lexicone.com/game/b/index.html",
            "s3://ng.lexicone.com/big20/runs/2026-11-24/index.html"
        ]
    );
}

/// A dry run deletes nothing, so it never prints the "!!!" healthcheck.sh
/// turns into a failed deploy, and it shows the whole list even where a
/// live run would refuse; a live run refuses the same prefix loudly and
/// deletes none of it.
#[test]
fn a_dry_run_lists_what_a_live_run_would_refuse_without_alarming() {
    if !have("bash") || !have("jq") {
        return;
    }
    let keys: Vec<String> = (0..30).map(|i| format!("game/g{i}/index.html")).collect();
    let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
    let d = Deploy::new(&refs);
    d.list(&keys[..1]);

    let dry = d.prune(false);
    let out = text(&dry);
    assert!(dry.status.success(), "{out}");
    assert!(!out.contains("!!!"), "{out}");
    assert!(out.contains("29 of 30 pages under game/"), "{out}");
    assert_eq!(out.matches("would delete").count(), 29, "{out}");
    assert!(d.removed().is_empty());

    let live = d.prune(true);
    assert!(!live.status.success());
    assert!(
        text(&live).contains("!!! prune: 29 of 30"),
        "{}",
        text(&live)
    );
    assert!(d.removed().is_empty());
}

/// No page list (no build has written one yet): a dry run says so quietly,
/// a live run refuses with "!!!"; neither deletes anything.
#[test]
fn without_a_page_list_nothing_is_deleted() {
    if !have("bash") || !have("jq") {
        return;
    }
    let d = Deploy::new(&["game/a/index.html"]);
    let dry = d.prune(false);
    assert!(dry.status.success(), "{}", text(&dry));
    assert!(!text(&dry).contains("!!!"));
    let live = d.prune(true);
    assert!(!live.status.success());
    assert!(
        text(&live).contains("!!! prune: no list"),
        "{}",
        text(&live)
    );
    assert!(d.removed().is_empty());
}
