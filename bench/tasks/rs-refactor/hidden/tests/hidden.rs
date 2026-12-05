use cfgdemo::config::{parse_config, ConfigError};

#[test]
fn ok_path() {
    let c = parse_config("name=x\nport=1").unwrap();
    assert_eq!((c.name.as_str(), c.port, c.workers), ("x", 1, None));
}

#[test]
fn errors() {
    assert!(matches!(parse_config("port=1"), Err(ConfigError::MissingKey(k)) if k == "name"));
    assert!(matches!(parse_config("name=a"), Err(ConfigError::MissingKey(k)) if k == "port"));
    assert!(matches!(parse_config("name=a\nport=99999"),
        Err(ConfigError::BadNumber { key, value }) if key == "port" && value == "99999"));
    assert!(matches!(parse_config("name=a\nport=1\nworkers=-1"),
        Err(ConfigError::BadNumber { key, .. }) if key == "workers"));
    assert!(matches!(parse_config("name=a\nport=1\ncolor=red"), Err(ConfigError::UnknownKey(k)) if k == "color"));
    let e: Box<dyn std::error::Error> = Box::new(ConfigError::MissingKey("name".into()));
    assert!(e.to_string().contains("name"));
}
