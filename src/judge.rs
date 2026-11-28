//! `flow judge`: a fresh, read-only Claude (`claude -p`) that passes a gate the user
//! delegated to it, on a brief flow fixes (src/judge.md) and the gate's artifacts.

use crate::config::{Phase, State};
use crate::error::{bail, Error, Result};
use crate::markdown::Sections;
use crate::paths::{file_name, read_text};
use crate::repo::{git, Repo};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Write as _;
use std::process::{Command, Stdio};

/// The gates the user can delegate to the judge.
pub const GATES: [Phase; 3] = [Phase::Spec, Phase::Tickets, Phase::Review];
/// Rejections of one gate, since it was delegated, before the judge hands it back.
pub const MAX_REJECTS: usize = 3;
/// The most of the diff the brief carries; the judge reads the rest itself.
const MAX_DIFF: usize = 200_000;
const BRIEF: &str = include_str!("judge.md");
/// The judge reads; it never writes or runs anything.
const TOOLS: &str = "Read,Grep,Glob";

pub const VERDICTS: [&str; 3] = ["approve", "reject", "ask-user"];

/// The judge's rejections of `gate` since the user last delegated it (none when it isn't).
pub fn rejects(st: &State, gate: Phase) -> usize {
    let Some(since) = st.delegated(gate).map(|d| d.judgements) else {
        return 0;
    };
    let mine = |j: &&crate::config::Judgement| j.gate == gate.name() && j.verdict == "reject";
    st.judgements().iter().skip(since).filter(mine).count()
}

/// Whether the judge handed `gate` back to the user: it rejected it MAX_REJECTS times
/// since it was delegated, so `flow judge` refuses until the user approves it or
/// delegates it again.
pub fn handed_back(st: &State, gate: Phase) -> bool {
    rejects(st, gate) >= MAX_REJECTS
}

/// Gates as a list for the user: `spec, review`.
pub fn names(gates: &[Phase]) -> String {
    gates.iter().map(|g| g.name()).collect::<Vec<_>>().join(", ")
}

#[derive(Deserialize)]
pub struct Verdict {
    pub verdict: String,
    pub summary: String,
    /// What blocks: a reject has some, an approve none.
    #[serde(default)]
    pub findings: Vec<String>,
    /// What is worth fixing but doesn't block.
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub questions: Vec<String>,
}

fn schema() -> Value {
    let strings = |description: &str| json!({"type": "array", "items": {"type": "string"}, "description": description});
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["verdict", "summary", "findings", "notes", "questions"],
        "properties": {
            "verdict": {"enum": VERDICTS},
            "summary": {"type": "string"},
            "findings": strings("What blocks approval. Empty when the verdict is approve."),
            "notes": strings("Worth fixing, but not blocking."),
            "questions": strings("Decisions only the user can make."),
        },
    })
}

/// `text` in a tag the brief explains: who wrote it, and where it comes from.
fn tagged(tag: &str, path: &str, text: &str) -> String {
    format!("<{tag} path=\"{path}\">\n{}\n</{tag}>\n\n", text.trim_end())
}

/// What the judge reads for `gate`, as the brief's {artifacts}.
fn artifacts(repo: &Repo, fid: &str, st: &State, gate: Phase) -> Result<String> {
    let (d, work) = (repo.fdir(fid), &repo.work_rel);
    let mut out = String::new();
    let mut own = |name: &str, path: &std::path::Path| -> Result<()> {
        if path.is_file() {
            out += &tagged("artifact", &format!("{work}/{fid}/{name}"), &read_text(path)?);
        }
        Ok(())
    };
    own("research.md", &d.join("research.md"))?;
    own("spec.md", &d.join("spec.md"))?;
    if gate != Phase::Spec {
        for t in repo.tickets(fid) {
            own(&format!("tickets/{}", file_name(&t)), &t)?;
        }
    }
    let standing = repo.work.join("STANDING.md");
    if gate != Phase::Spec && standing.is_file() {
        out += &tagged("rules", &format!("{work}/STANDING.md"), &read_text(&standing)?);
    }
    if gate == Phase::Review {
        let gates = st.gates().map_or_else(Vec::new, |g| {
            let line = |r: &crate::config::GateResult| {
                format!("[{}] {} => exit {}", r.source, r.command, r.exit)
            };
            g.results.iter().map(line).collect()
        });
        out += &tagged("flow", "gate results", &gates.join("\n"));
        let exclude = format!(":(exclude){work}");
        let mut diff =
            git(&repo.root, &["diff", "--no-color", "--no-ext-diff", "HEAD", "--", ".", &exclude])?;
        if diff.len() > MAX_DIFF {
            let cut = (0..=MAX_DIFF).rev().find(|&i| diff.is_char_boundary(i)).unwrap_or(0);
            diff.truncate(cut);
            diff += "\n[diff cut short: read the changed files themselves]";
        }
        out += &tagged("artifact", "git diff HEAD", &diff);
        let new = git(&repo.root, &["ls-files", "-o", "--exclude-standard", "--", ".", &exclude])?;
        out += &tagged("flow", "new files (not in the diff: read them)", &new);
    }
    Ok(out)
}

/// The judge's earlier verdicts on `gate`, oldest first, as flow recorded them; empty when
/// it has given none. With them it checks its findings were fixed instead of starting over.
fn earlier(st: &State, gate: Phase) -> String {
    let list = |name: &str, items: &[String]| {
        let lines: String = items.iter().map(|i| format!("- {i}\n")).collect();
        if lines.is_empty() {
            lines
        } else {
            format!("{name}:\n{lines}")
        }
    };
    let mine = st.judgements().iter().filter(|j| j.gate == gate.name());
    let rounds: Vec<String> = mine
        .enumerate()
        .map(|(n, j)| {
            format!(
                "round {} ({}): {} — {}\n{}{}{}",
                n + 1,
                j.at,
                j.verdict,
                j.summary,
                list("findings", &j.findings),
                list("notes", &j.notes),
                list("questions", &j.questions)
            )
        })
        .collect();
    if rounds.is_empty() {
        return String::new();
    }
    tagged("flow", "your earlier verdicts on this gate", &rounds.join("\n"))
}

/// The prompt: the brief with the gate's criteria, its artifacts and the earlier verdicts.
pub fn prompt(repo: &Repo, fid: &str, st: &State, gate: Phase) -> Result<String> {
    let brief = Sections::parse(BRIEF);
    let text = brief.get("brief").replace("{criteria}", brief.get(gate.name()));
    let text = text.replace("{gate}", gate.name()).replace("{work_dir}", &repo.work_rel);
    let text = text.replace("{feature}", &format!("{fid} ({})", st.title));
    let artifacts = artifacts(repo, fid, st, gate)? + &earlier(st, gate);
    Ok(text.replace("{artifacts}", &artifacts))
}

/// Runs the judge on `prompt` for its verdict.
pub fn ask(repo: &Repo, prompt: &str) -> Result<Verdict> {
    let mut c = Command::new("claude");
    c.args(["-p", "--output-format", "json", "--no-session-persistence"]);
    c.args(["--tools", TOOLS, "--allowedTools", TOOLS, "--json-schema", &schema().to_string()]);
    if let Some(model) = &repo.config.judge.model {
        c.args(["--model", model]);
    }
    if let Some(budget) = repo.config.judge.max_budget_usd {
        c.args(["--max-budget-usd", &budget.to_string()]);
    }
    c.current_dir(&repo.root).stdin(Stdio::piped()).stdout(Stdio::piped());
    let cant = |e| Error(format!("cannot run claude, which `flow judge` runs as the judge: {e}"));
    let mut child = c.spawn().map_err(cant)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(prompt.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    let reply: Value = serde_json::from_slice(&out.stdout).map_err(|e| {
        let stdout = String::from_utf8_lossy(&out.stdout);
        Error(format!("the judge's reply is not JSON ({e}): {}", stdout.trim()))
    })?;
    let failed = reply.get("is_error").and_then(Value::as_bool) != Some(false);
    if failed || !out.status.success() {
        let what = reply.get("subtype").and_then(Value::as_str).unwrap_or("error");
        let result = reply.get("result").and_then(Value::as_str).unwrap_or("");
        bail!("the judge failed ({what}): {}", result.trim());
    }
    let verdict = reply.get("structured_output").cloned().unwrap_or(Value::Null);
    let verdict: Verdict = serde_json::from_value(verdict)
        .map_err(|e| Error(format!("the judge gave no verdict ({e})")))?;
    if !VERDICTS.contains(&verdict.verdict.as_str()) {
        bail!("the judge's verdict {:?} is not one of {}", verdict.verdict, VERDICTS.join(", "));
    }
    // A verdict and its findings that disagree record nothing: only a finding blocks.
    match (verdict.verdict.as_str(), verdict.findings.is_empty()) {
        ("reject", true) => bail!(
            "the judge rejected without a finding (its notes don't block); nothing recorded: \
             run it again"
        ),
        ("approve", false) => bail!(
            "the judge approved but listed findings, which block; nothing recorded: run it again"
        ),
        _ => {}
    }
    Ok(verdict)
}
