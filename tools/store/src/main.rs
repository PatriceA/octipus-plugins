//! `store <command> [options]`: the octipus-plugins store tooling.

use store::cmd;

const USAGE: &str = "usage: store <check|build|test-plugins|report|stats|site-data|keys|sign|publish|release> [options]";

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some((name, rest)) = argv.split_first() else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    let code = match name.as_str() {
        "check" => cmd::check::main(rest),
        "build" => cmd::build::main(rest),
        "test-plugins" => cmd::test_plugins::main(rest),
        "report" => cmd::report::main(rest),
        "stats" => cmd::stats::main(rest),
        "site-data" => cmd::site_data::main(rest),
        "keys" => cmd::keys::main(rest),
        "sign" => cmd::sign::main(rest),
        "publish" => cmd::publish::main(rest),
        "release" => cmd::release::main(rest),
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
            0
        }
        other => {
            eprintln!("store: unknown command {other}\n{USAGE}");
            2
        }
    };
    std::process::exit(code);
}
