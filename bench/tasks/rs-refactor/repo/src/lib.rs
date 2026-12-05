pub mod config;

use config::{parse_config, Config};

/// Load config from text and return the effective port, defaulting workers to 4.
pub fn effective(text: &str) -> (u16, u32) {
    let c: Config = parse_config(text);
    (c.port, c.workers.unwrap_or(4))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_defaults() {
        assert_eq!(effective("name=a\nport=80"), (80, 4));
    }
}
