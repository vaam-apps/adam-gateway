//! `--name value`, `--name=value` and bare `--name` flags. The tool reads no environment variable.

use std::collections::BTreeMap;
use std::str::FromStr;

/// The parsed command line after the subcommand.
#[derive(Debug, Default)]
pub struct Flags(BTreeMap<String, String>);

impl Flags {
    /// Parse. A flag with no value (the next argument is another flag, or there is none) is `true`.
    ///
    /// # Errors
    /// An argument that is not a flag.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        let mut at = 0;
        while at < args.len() {
            let Some(flag) = args[at].strip_prefix("--") else {
                return Err(format!("not a flag: {}", args[at]));
            };
            if let Some((name, value)) = flag.split_once('=') {
                map.insert(name.to_owned(), value.to_owned());
                at += 1;
            } else if args.get(at + 1).is_some_and(|next| !next.starts_with("--")) {
                map.insert(flag.to_owned(), args[at + 1].clone());
                at += 2;
            } else {
                map.insert(flag.to_owned(), "true".to_owned());
                at += 1;
            }
        }
        Ok(Self(map))
    }

    /// A value, or `default` when the flag is absent.
    ///
    /// # Errors
    /// The flag is present and does not parse.
    pub fn get<T: FromStr>(&self, name: &str, default: T) -> Result<T, String> {
        match self.0.get(name) {
            None => Ok(default),
            Some(value) => value
                .parse()
                .map_err(|_| format!("--{name}: cannot read {value:?}")),
        }
    }

    /// The raw value, if present.
    #[must_use]
    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Whether a bare flag is present.
    #[must_use]
    pub fn on(&self, name: &str) -> bool {
        self.0.get(name).is_some_and(|v| v != "false")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn flags_read_both_spellings_and_bare_switches() {
        let f = Flags::parse(&args(&["--streams", "1000", "--hold=30", "--drain"])).unwrap();
        assert_eq!(f.get("streams", 0u64).unwrap(), 1000);
        assert_eq!(f.get("hold", 0u64).unwrap(), 30);
        assert!(f.on("drain"));
        assert!(!f.on("other"));
        assert_eq!(f.get("tps", 40u64).unwrap(), 40);
        assert!(Flags::parse(&args(&["x"])).is_err());
    }
}
