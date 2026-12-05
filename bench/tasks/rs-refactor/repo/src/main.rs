fn main() {
    let text = std::fs::read_to_string("app.conf").unwrap_or_default();
    let cfg = cfgdemo::config::parse_config(&text);
    println!("{} listening on {}", cfg.name, cfg.port);
}
