use serde_json::Value;
use std::{error::Error, fmt};

#[derive(Debug)]
pub(crate) struct UsageError(pub(crate) &'static str);

impl fmt::Display for UsageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for UsageError {}

pub(crate) fn usage(message: &'static str) -> Box<dyn Error> {
    Box::new(UsageError(message))
}

pub(crate) const MAX_MILLIS: u64 = 60_000;

pub(crate) fn millis(s: &str) -> Option<u64> {
    let (value, factor) = s
        .strip_suffix("ms")
        .map(|x| (x, 1))
        .or_else(|| s.strip_suffix('s').map(|x| (x, 1000)))?;
    value
        .parse::<u64>()
        .ok()?
        .checked_mul(factor)
        .filter(|v| *v <= MAX_MILLIS)
}

pub(crate) fn print_human(value: &Value) {
    print_fields(value, 0);
}

fn print_fields(value: &Value, depth: usize) {
    if let Some(map) = value.as_object() {
        for (key, v) in map {
            print!("{:depth$}{key}: ", "");
            if v.get("count").is_some() && v.get("dropped").is_some() {
                for field in ["count", "min", "p50", "p95", "p99", "max", "dropped"] {
                    if let Some(x) = v.get(field) {
                        print!(" {field}={x}");
                    }
                }
                println!();
            } else if v.is_object() || v.get(0).is_some_and(Value::is_object) {
                println!();
                print_fields(v, depth + 2);
            } else if let Some(s) = v.as_str().filter(|s| !s.chars().any(char::is_control)) {
                println!("{s}");
            } else {
                println!("{v}");
            }
        }
    } else if let Some(list) = value.as_array() {
        for (index, item) in list.iter().enumerate() {
            if index != 0 {
                println!();
            }
            print_fields(item, depth)
        }
    }
}
