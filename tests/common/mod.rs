//! Integration-test harness: temp HOME/CCMEM_HOME, synthetic fixtures, binary runner.
#![allow(dead_code)]
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub struct Env {
    pub dir: tempfile::TempDir,
    pub home: PathBuf,
    pub data: PathBuf,
    pub claude: PathBuf,
    pub a: PathBuf,
    pub b: PathBuf,
    pub now: Option<String>,
}

pub fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ccmem")
}

impl Env {
    /// Fixtures only; nothing enrolled.
    pub fn bare() -> Env {
        Env::bare_with(false)
    }

    /// Fixtures (optionally including the Phase 4 evaluation sessions); nothing enrolled.
    pub fn bare_with(eval: bool) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let fx = root.join("fx");
        std::fs::create_dir_all(&fx).unwrap();
        let o = Command::new(bin())
            .args(["--json", "fixture", "generate", "--out"])
            .arg(&fx)
            .args(if eval { &["--eval"][..] } else { &[][..] })
            .env("HOME", fx.join("home"))
            .env("CCMEM_HOME", root.join("data"))
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        // Never touch the real launchd: route launchctl to a recording fake.
        let data = root.join("data");
        std::fs::create_dir_all(&data).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fake = root.join("fake-launchctl");
        std::fs::write(&fake, format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 0\n", root.join("launchctl.log").display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(data.join("config.toml"), format!("[scheduler]\nlaunchctl_path = \"{}\"\n", fake.display())).unwrap();
        Env { home: fx.join("home"), data: root.join("data"), claude: fx.join("home/.claude"), a: fx.join("work/project-a"), b: fx.join("work/project-b"), dir, now: None }
    }

    /// Fixtures plus both projects enrolled before the fixture timestamps, and synced.
    pub fn enrolled() -> Env {
        Env::enrolled_with(false)
    }

    /// Like `enrolled`, with the evaluation fixture sessions.
    pub fn enrolled_with(eval: bool) -> Env {
        let mut e = Env::bare_with(eval);
        e.now = Some("2026-09-30T00:00:00Z".into());
        let sa = e.root().join("stores/a");
        let sb = e.root().join("stores/b");
        e.ok(&e.a.clone(), &["init", "--store", sa.to_str().unwrap()]);
        e.ok(&e.b.clone(), &["init", "--store", sb.to_str().unwrap()]);
        e.now = None;
        e.ok(&e.a.clone(), &["sync", "--all"]);
        e
    }

    /// Rewrite config.toml: keep the fake launchctl and append `extra` TOML.
    pub fn config(&self, extra: &str) {
        let fake = self.root().join("fake-launchctl");
        std::fs::write(self.data.join("config.toml"), format!("[scheduler]\nlaunchctl_path = \"{}\"\n{extra}\n", fake.display())).unwrap();
    }

    pub fn root(&self) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).unwrap()
    }

    pub fn cmd(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(bin());
        c.args(args).current_dir(cwd).env_clear().env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin").env("HOME", &self.home).env("CCMEM_HOME", &self.data);
        if let Some(n) = &self.now {
            c.env("CCMEM_NOW", n);
        }
        c
    }

    pub fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.cmd(cwd, args).output().unwrap()
    }

    pub fn run_stdin(&self, cwd: &Path, args: &[&str], stdin: &str) -> Output {
        use std::io::Write;
        let mut ch = self.cmd(cwd, args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        ch.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
        ch.wait_with_output().unwrap()
    }

    /// Run with --json, assert success, return `.data`.
    pub fn ok(&self, cwd: &Path, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let o = self.run(cwd, &a);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or_else(|_| panic!("non-JSON stdout for {args:?}: {} / {}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)));
        assert!(o.status.success() && v["ok"] == true, "command {args:?} failed: {v} {}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(v["schema_version"], 1);
        v["data"].clone()
    }

    /// Run with --json, expect failure; return (exit code, error object).
    pub fn err(&self, cwd: &Path, args: &[&str]) -> (i32, Value) {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let o = self.run(cwd, &a);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap_or(Value::Null);
        assert!(!o.status.success(), "expected failure for {args:?}: {v}");
        (o.status.code().unwrap_or(-1), v["error"].clone())
    }

    pub fn session_file(&self, project: &Path, sid: &str) -> PathBuf {
        let enc = project.display().to_string().replace(['/', '.', ' '], "-");
        self.claude.join("projects").join(enc).join(format!("{sid}.jsonl"))
    }

    pub fn sqlite_count(&self, store: &str, sql: &str) -> i64 {
        let c = rusqlite::Connection::open(self.root().join("stores").join(store).join("memory.sqlite3")).unwrap();
        c.query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

pub fn hits(v: &Value) -> Vec<Value> {
    v["hits"].as_array().cloned().unwrap_or_default()
}
