//! Command-line options the way Node's `util.parseArgs` read them: `--x v`,
//! `--x=v`, booleans, repeated options, `--` ends the options. An unknown
//! option, a missing value or an unexpected positional is an error.

use crate::util::Result;
use anyhow::bail;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Str,
    Bool,
    Many,
}

pub struct Args {
    pub values: BTreeMap<String, Vec<String>>,
    pub positionals: Vec<String>,
}

impl Args {
    /// `spec`: (name, kind, default); `positionals`: whether they are allowed.
    pub fn parse(argv: &[String], spec: &[(&str, Kind, Option<&str>)], positionals: bool) -> Result<Args> {
        let mut values: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut pos = Vec::new();
        let mut i = 0;
        while i < argv.len() {
            let a = &argv[i];
            i += 1;
            if a == "--" {
                pos.extend(argv[i..].iter().cloned());
                break;
            }
            if let Some(body) = a.strip_prefix("--") {
                let (name, inline) = match body.split_once('=') {
                    Some((n, v)) => (n, Some(v.to_string())),
                    None => (body, None),
                };
                let Some(&(_, kind, _)) = spec.iter().find(|s| s.0 == name) else {
                    bail!("Unknown option '--{name}'");
                };
                if kind == Kind::Bool {
                    if inline.is_some() {
                        bail!("Option '--{name}' does not take an argument");
                    }
                    values.insert(name.into(), vec!["true".into()]);
                    continue;
                }
                // As Node: the next argument is the value whatever it is
                // (`-` included); one that looks like an option is ambiguous.
                let v = match inline {
                    Some(v) => v,
                    None if i < argv.len() => {
                        i += 1;
                        let v = &argv[i - 1];
                        if v.len() > 1 && v.starts_with('-') {
                            bail!("Option '--{name}' argument is ambiguous.\nDid you forget to specify the option argument for '--{name}'?\nTo specify an option argument starting with a dash use '--{name}=-XYZ'.");
                        }
                        v.clone()
                    }
                    None => bail!("Option '--{name} <value>' argument missing"),
                };
                let e = values.entry(name.into()).or_default();
                if kind == Kind::Str {
                    e.clear();
                }
                e.push(v);
            } else if a.starts_with('-') && a.len() > 1 {
                bail!("Unknown option '{a}'");
            } else if positionals {
                pos.push(a.clone());
            } else {
                bail!("Unexpected argument '{a}'. This command does not take positional arguments");
            }
        }
        for (name, _, default) in spec {
            if let Some(d) = default {
                values.entry(name.to_string()).or_insert_with(|| vec![d.to_string()]);
            }
        }
        Ok(Args { values, positionals: pos })
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).and_then(|v| v.last()).map(String::as_str)
    }
    pub fn flag(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }
    pub fn many(&self, name: &str) -> Vec<String> {
        self.values.get(name).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(a: &[&str]) -> Result<Args> {
        let argv: Vec<String> = a.iter().map(|s| s.to_string()).collect();
        Args::parse(&argv, &[("file", Kind::Str, None), ("yes", Kind::Bool, None), ("pub", Kind::Many, None)], true)
    }

    #[test]
    fn reads_options_as_node_parse_args_does() {
        assert_eq!(parse(&["--file", "-"]).unwrap().get("file"), Some("-"));
        assert_eq!(parse(&["--file=-x"]).unwrap().get("file"), Some("-x"));
        assert_eq!(parse(&["--pub", "a", "--pub=b", "x"]).unwrap().many("pub"), ["a", "b"]);
        assert!(format!("{:#}", parse(&["--file", "--yes"]).err().unwrap()).contains("argument is ambiguous"));
        assert!(format!("{:#}", parse(&["--file"]).err().unwrap()).contains("argument missing"));
        assert!(format!("{:#}", parse(&["--yes=1"]).err().unwrap()).contains("does not take an argument"));
        assert!(format!("{:#}", parse(&["--nope"]).err().unwrap()).contains("Unknown option '--nope'"));
        assert_eq!(parse(&["-", "--", "--yes"]).unwrap().positionals, ["-", "--yes"]);
    }
}
