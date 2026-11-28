//! Ansible variable-wiring scanner — static analysis that every variable
//! templated in playbooks/roles/tasks/templates traces to a definition
//! (group_vars, host_vars, inventories, infrastructure files, role
//! defaults/vars, play vars, register:, set_fact:, loop vars, vault keys),
//! and the reverse: definitions never consumed anywhere.
//!
//! Classifies forward references by failure mode:
//!   - hard          — bare `{{ x }}` refs (runtime error / dead code if undefined)
//!   - empty-default — `default('')`/`[]`/`{}` — the silent-noop bug class:
//!                     a missing key silently disables the feature
//!   - optional      — real fallback like `default(infra_port_x)` — intentional
//!                     override hook, not reported
//!
//! Vault keys are external state — extracted by running a configurable
//! command (default: `scripts/view-vault.sh --keys` when present).
//!
//! A baseline file (one `varname` or `rule:varname` per line) suppresses
//! known violations so repos can adopt the lint incrementally and gates
//! only block NEW violations.

use crate::scanners::ScannerIssue;
use crate::utils::{build_exclusions, is_excluded_rel, walk_project, Result};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

const MAGIC: &[&str] = &[
    "item", "hostvars", "groups", "group_names", "inventory_hostname", "inventory_hostname_short",
    "play_hosts", "ansible_play_hosts", "role_name", "role_path", "playbook_dir", "inventory_dir",
    "inventory_file", "ansible_version", "ansible_check_mode", "ansible_diff_mode", "ansible_facts",
    "omit", "ansible_loop", "loop", "ansible_run_tags", "ansible_skip_tags", "ansible_verbosity",
    "ansible_inventory_sources", "ansible_limit", "environment", "vars",
];

const JINJA_WORDS: &[&str] = &[
    "default", "join", "length", "string", "int", "float", "bool", "list", "dict", "lower", "upper",
    "b64encode", "b64decode", "to_json", "to_yaml", "from_json", "from_yaml", "quote", "trim",
    "regex_replace", "replace", "split", "first", "last", "sort", "unique", "flatten", "map",
    "select", "reject", "selectattr", "rejectattr", "groupby", "sum", "min", "max", "round",
    "format", "indent", "basename", "dirname", "expanduser", "realpath", "mandatory", "combine",
    "dict2items", "items2dict", "subelements", "lookup", "query", "is", "defined", "undefined",
    "not", "and", "or", "in", "true", "false", "none", "True", "False", "None", "if", "else",
    "endif", "truthy", "falsy", "eq", "ne", "lt", "gt", "le", "ge", "iterable", "number",
    "mapping", "sequence", "sameas", "version", "divisibleby", "even", "odd", "search", "match",
    "abs", "attr", "count", "d", "e", "escape", "hash", "items", "keys", "values", "reverse",
    "safe", "slice", "to_nice_json", "to_nice_yaml", "extract", "zip", "random", "namespace",
];

const WHEN_WORDS: &[&str] = &[
    "is", "defined", "not", "and", "or", "in", "true", "false", "none", "True", "False", "None",
    "truthy", "falsy", "undefined", "eq", "ne", "lt", "gt", "le", "ge", "iterable", "string",
    "number", "mapping", "sequence", "sameas", "version", "divisibleby", "even", "odd", "search",
    "match", "regex", "success", "failed", "changed", "skipped", "reachable",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RefClass {
    Hard = 0,
    EmptyDefault = 1,
    Optional = 2,
}

struct Use {
    files: HashSet<String>,
    worst: RefClass,
}

pub struct AnsibleVarsScanner {
    vault_keys_command: Option<String>,
    check_reverse: bool,
    check_empty_default: bool,
    check_hard: bool,
    baseline_file: Option<String>,
    extra_magic: Vec<String>,
    excluded: Vec<String>,
}

impl AnsibleVarsScanner {
    pub fn new() -> Self {
        Self {
            vault_keys_command: None,
            check_reverse: true,
            check_empty_default: true,
            check_hard: true,
            baseline_file: None,
            extra_magic: Vec::new(),
            excluded: build_exclusions(&[], false),
        }
    }

    pub fn with_config(
        vault_keys_command: Option<String>,
        check_reverse: bool,
        check_empty_default: bool,
        check_hard: bool,
        baseline_file: Option<String>,
        extra_magic: Vec<String>,
        excluded: Vec<String>,
    ) -> Self {
        Self {
            vault_keys_command,
            check_reverse,
            check_empty_default,
            check_hard,
            baseline_file,
            extra_magic,
            excluded,
        }
    }

    pub fn scan(&self, project_path: &str) -> Result<Vec<ScannerIssue>> {
        let root = Path::new(project_path);
        let baseline = self.load_baseline(root);

        // ---- pass 1: collect candidate files in ansible trees ----
        let mut yaml_files: Vec<PathBuf> = Vec::new();
        let mut tmpl_files: Vec<PathBuf> = Vec::new();
        for entry in walk_project(root, &self.excluded, 10).filter(|e| e.file_type().is_file()) {
            let path = entry.path();
            let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().to_string();
            if is_excluded_rel(&rel, &self.excluded) {
                continue;
            }
            let rel_l = rel.to_lowercase();
            let in_tree = rel_l.contains("ansible/")
                || rel_l.contains("playbooks/")
                || rel_l.contains("/roles/")
                || rel_l.contains("group_vars/")
                || rel_l.contains("host_vars/");
            if !in_tree {
                continue;
            }
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name.ends_with(".yml") || name.ends_with(".yaml") {
                yaml_files.push(path.to_path_buf());
            } else if name.ends_with(".j2") || name.ends_with(".jinja2") {
                tmpl_files.push(path.to_path_buf());
            }
        }
        if yaml_files.is_empty() && tmpl_files.is_empty() {
            return Ok(Vec::new()); // no ansible tree — silent
        }

        // ---- pass 2: definitions ----
        let mut defined: HashSet<String> = MAGIC.iter().map(|s| s.to_string()).collect();
        for m in &self.extra_magic {
            defined.insert(m.clone());
        }
        let mut defined_src: HashMap<String, String> = HashMap::new();

        for f in &yaml_files {
            let rel = f.strip_prefix(root).unwrap_or(f).to_string_lossy().to_string();
            let rel_l = rel.to_lowercase();
            let is_def_file = rel_l.contains("group_vars/")
                || rel_l.contains("host_vars/")
                || rel_l.contains("inventories/")
                || rel_l.contains("infrastructure/")
                || Regex::new(r"roles/[^/]+/(defaults|vars)/").unwrap().is_match(&rel_l);
            if !is_def_file {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(f) {
                if let Ok(serde_yaml::Value::Mapping(map)) = serde_yaml::from_str::<serde_yaml::Value>(&text) {
                    for (k, _) in map {
                        if let serde_yaml::Value::String(key) = k {
                            defined.insert(key.clone());
                            defined_src.entry(key).or_insert(rel.clone());
                        }
                    }
                }
            }
        }

        // vault keys via external command
        let vault_cmd = self
            .vault_keys_command
            .clone()
            .or_else(|| {
                let cand = root.join("scripts/view-vault.sh");
                if cand.exists() {
                    Some(format!("{} --keys", cand.to_string_lossy()))
                } else {
                    None
                }
            });
        if let Some(cmd) = vault_cmd {
            if let Some(keys) = run_key_command(&cmd, root) {
                for k in keys {
                    defined.insert(k.clone());
                    defined_src.entry(k).or_insert_with(|| "vault".to_string());
                }
            }
        }

        // ---- pass 3: scan files for inline definitions + uses ----
        let re_register = Regex::new(r"(?m)^\s*register:\s*([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        let re_setfact = Regex::new(r"(?m)^\s*(?:[A-Za-z0-9_.]+\.)?set_fact:\s*\n((?:\s+[A-Za-z_][A-Za-z0-9_]*:.*\n)+)").unwrap();
        let re_sfkey = Regex::new(r"(?m)^\s+([A-Za-z_][A-Za-z0-9_]*):").unwrap();
        let re_varsblock = Regex::new(r"(?m)^\s*vars:\s*\n((?:\s+[A-Za-z_][A-Za-z0-9_]*:.*\n?)+)").unwrap();
        let re_loopvar = Regex::new(r"loop_var:\s*([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        let re_jinjafor = Regex::new(r"\{%[-+]?\s*for\s+([A-Za-z_][A-Za-z0-9_]*)(?:\s*,\s*([A-Za-z_][A-Za-z0-9_]*))?\s+in").unwrap();
        let re_jinjaset = Regex::new(r"\{%[-+]?\s*set\s+([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        let re_varref = Regex::new(r"(?s)\{\{(.*?)\}\}").unwrap();
        // NOTE: the regex crate has no lookbehind — tokens are filtered by
        // inspecting the preceding character at the match position instead.
        let re_ident = Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*)").unwrap();
        let re_empty_def = Regex::new(r#"default\s*\(\s*(''|""|\[\]|\{\})\s*\)"#).unwrap();
        let re_when = Regex::new(r"(?m)^\s*-?\s*(?:when|until|failed_when|changed_when|that):\s*(.+)$").unwrap();
        let re_whenli = Regex::new(r#"(?m)^\s+-\s+([A-Za-z_][A-Za-z0-9_ .|'"!=<>-]+)$"#).unwrap();
        let re_word = Regex::new(r"\b([A-Za-z_][A-Za-z0-9_]*)\b").unwrap();
        let jinja_words: HashSet<&str> = JINJA_WORDS.iter().copied().collect();
        let when_words: HashSet<&str> = WHEN_WORDS.iter().copied().collect();

        let mut uses: HashMap<String, Use> = HashMap::new();
        let mut add_use = |uses: &mut HashMap<String, Use>, name: &str, cls: RefClass, file: &str| {
            let u = uses.entry(name.to_string()).or_insert_with(|| Use {
                files: HashSet::new(),
                worst: RefClass::Optional,
            });
            u.files.insert(file.to_string());
            if cls < u.worst {
                u.worst = cls;
            }
        };

        let all_files: Vec<&PathBuf> = yaml_files.iter().chain(tmpl_files.iter()).collect();
        for f in all_files {
            let Ok(text) = std::fs::read_to_string(f) else { continue };
            let rel = f.strip_prefix(root).unwrap_or(f).to_string_lossy().to_string();

            for cap in re_register.captures_iter(&text) {
                defined.insert(cap[1].to_string());
            }
            for cap in re_setfact.captures_iter(&text) {
                for k in re_sfkey.captures_iter(&cap[1]) {
                    defined.insert(k[1].to_string());
                }
            }
            for cap in re_varsblock.captures_iter(&text) {
                for k in re_sfkey.captures_iter(&cap[1]) {
                    defined.insert(k[1].to_string());
                }
            }
            for cap in re_loopvar.captures_iter(&text) {
                defined.insert(cap[1].to_string());
            }
            for cap in re_jinjafor.captures_iter(&text) {
                defined.insert(cap[1].to_string());
                if let Some(second) = cap.get(2) {
                    defined.insert(second.as_str().to_string());
                }
            }
            for cap in re_jinjaset.captures_iter(&text) {
                defined.insert(cap[1].to_string());
            }

            // when-clause bare references count as (optional) uses
            for cap in re_when.captures_iter(&text) {
                let clause = &cap[1];
                if clause.contains("{{") {
                    continue;
                }
                for tok in re_word.captures_iter(clause) {
                    let t = &tok[1];
                    if !when_words.contains(t) {
                        add_use(&mut uses, t, RefClass::Optional, &format!("{} (when-clause)", rel));
                    }
                }
            }
            for cap in re_whenli.captures_iter(&text) {
                let clause = &cap[1];
                if clause.contains("{{") || !(clause.contains("is defined") || clause.contains("is not defined")) {
                    continue;
                }
                for tok in re_word.captures_iter(clause) {
                    let t = &tok[1];
                    if !when_words.contains(t) {
                        add_use(&mut uses, t, RefClass::Optional, &format!("{} (when-clause)", rel));
                    }
                }
            }

            for cap in re_varref.captures_iter(&text) {
                let expr = &cap[1];
                let ids: Vec<String> = re_ident
                    .captures_iter(expr)
                    .filter(|c| {
                        // skip attribute accesses (.foo) and quoted strings:
                        // inspect the char preceding the match start
                        let start = c.get(1).unwrap().start();
                        match expr[..start].chars().last() {
                            Some('.') | Some('\'') | Some('"') => false,
                            _ => true,
                        }
                    })
                    .map(|c| c.get(1).unwrap().as_str().to_string())
                    .collect();
                if ids.is_empty() {
                    continue;
                }
                let cls = if expr.contains("default") {
                    if re_empty_def.is_match(expr) {
                        RefClass::EmptyDefault
                    } else {
                        RefClass::Optional
                    }
                } else {
                    RefClass::Hard
                };
                for (i, tok) in ids.iter().enumerate() {
                    if jinja_words.contains(tok.as_str()) {
                        continue;
                    }
                    let tokcls = if i == 0 { cls } else { RefClass::Optional };
                    add_use(&mut uses, tok, tokcls, &rel);
                }
            }
        }

        // ---- pass 4: classify and emit ----
        let is_defined = |name: &str| {
            defined.contains(name)
                || name.starts_with("ansible_")
                || name == "item"
                || (name.starts_with("item") && name[4..].chars().all(|c| c.is_ascii_digit()) && name.len() > 4)
        };
        let suppressed = |rule: &str, name: &str| {
            baseline.contains(name) || baseline.contains(&format!("{}:{}", rule, name))
        };

        let mut issues = Vec::new();
        let mut names: Vec<&String> = uses.keys().collect();
        names.sort();
        for name in names {
            if is_defined(name) {
                continue;
            }
            let u = &uses[name];
            match u.worst {
                RefClass::Hard if self.check_hard => {
                    if suppressed("ansible-var-undefined", name) {
                        continue;
                    }
                    let mut files: Vec<&String> = u.files.iter().collect();
                    files.sort();
                    issues.push(ScannerIssue::new(
                        "ansible-var-undefined",
                        "error",
                        files[0],
                        format!(
                            "variable '{}' referenced bare (no default) but defined nowhere — runtime error or dead code",
                            name
                        ),
                    ));
                }
                RefClass::EmptyDefault if self.check_empty_default => {
                    if suppressed("ansible-var-empty-default", name) {
                        continue;
                    }
                    let mut files: Vec<&String> = u.files.iter().collect();
                    files.sort();
                    issues.push(ScannerIssue::new(
                        "ansible-var-empty-default",
                        "warning",
                        files[0],
                        format!(
                            "variable '{}' has empty default('')/[]/{{}} and is defined nowhere — missing key silently disables the feature",
                            name
                        ),
                    ));
                }
                _ => {}
            }
        }

        // reverse: defined but never referenced
        if self.check_reverse {
            let mut src_names: Vec<(&String, &String)> = defined_src.iter().collect();
            src_names.sort_by_key(|(n, _)| n.clone());
            for (name, src) in src_names {
                if uses.contains_key(name) || name.starts_with("ansible_") {
                    continue;
                }
                if suppressed("ansible-var-unused", name) {
                    continue;
                }
                issues.push(ScannerIssue::new(
                    "ansible-var-unused",
                    "info",
                    src,
                    format!(
                        "variable '{}' defined but never referenced — dead config or broken wiring",
                        name
                    ),
                ));
            }
        }

        Ok(issues)
    }

    fn load_baseline(&self, root: &Path) -> HashSet<String> {
        let mut out = HashSet::new();
        let path = self
            .baseline_file
            .clone()
            .map(PathBuf::from)
            .or_else(|| {
                let cand = root.join(".config/project-lint/ansible-vars-baseline.txt");
                if cand.exists() {
                    Some(cand)
                } else {
                    None
                }
            });
        if let Some(p) = path {
            let p = if p.is_absolute() { p } else { root.join(p) };
            if let Ok(text) = std::fs::read_to_string(&p) {
                for line in text.lines() {
                    let line = line.trim();
                    if !line.is_empty() && !line.starts_with('#') {
                        out.insert(line.to_string());
                    }
                }
            }
        }
        out
    }
}

/// Run an external command (shell form) that prints vault key names, one per
/// line. Returns None on any failure — vault keys are then simply unknown
/// and the scan degrades gracefully.
fn run_key_command(cmd: &str, root: &Path) -> Option<Vec<String>> {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let valid = Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").unwrap();
    Some(
        text.lines()
            .map(|l| l.trim().to_string())
            .filter(|l| valid.is_match(l))
            .collect(),
    )
}
