#[cfg(target_os = "linux")]
mod agent;
mod attach;
mod boot;
mod browser;
mod certs;
mod cli;
mod fetch;
mod host;
mod install;
mod label;
mod local;
mod mux;
mod output;
#[cfg(target_os = "linux")]
mod probe;
mod profile;
mod proto;
mod pulse;
mod remote;
mod run;
mod servers;
mod socks;
mod stealth;
mod sys;
mod target;
mod util;
mod wayland;
mod x11;
mod x11sec;

fn main() {
    #[cfg(target_os = "linux")]
    {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("agent") => agent::main(&args[2..]),
            Some("open") => agent::open_main(&args[2..]),
            _ => {}
        }
    }
    let cli = <cli::Cli as clap::Parser>::parse();
    let code = match host::run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("rembro: {e}");
            1
        }
    };
    std::process::exit(code);
}
