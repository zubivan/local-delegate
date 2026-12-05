#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub name: String,
    pub port: u16,
    pub workers: Option<u32>,
}

/// Parse `key=value` lines. Required: name, port. Optional: workers.
pub fn parse_config(text: &str) -> Config {
    let mut name = None;
    let mut port = None;
    let mut workers = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (k, v) = line.split_once('=').expect("line without '='");
        let (k, v) = (k.trim(), v.trim());
        match k {
            "name" => name = Some(v.to_string()),
            "port" => port = Some(v.parse::<u16>().expect("bad port")),
            "workers" => workers = Some(v.parse::<u32>().expect("bad workers")),
            other => panic!("unknown key {other}"),
        }
    }
    Config {
        name: name.expect("missing name"),
        port: port.expect("missing port"),
        workers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let c = parse_config("name = web\nport=8080\n# c\nworkers=3");
        assert_eq!(c, Config { name: "web".into(), port: 8080, workers: Some(3) });
    }
}
