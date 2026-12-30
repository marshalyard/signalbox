//! signalbox: keeps the platform as it was declared.

use std::process::ExitCode;
use std::sync::Arc;

use telegraph::connection::Times;
use telegraph::deletion::Deletions;
use telegraph::guard::Guard;
use telegraph::process;
use telegraph::trace::Tracer;
use tokio::sync::oneshot;

use signalbox::config::Config;
use signalbox::server::Server;
use signalbox::state::{store, State};

const USAGE: &str = "usage:
  signalbox run <config.yaml>
  signalbox check <config.yaml>
  signalbox restored <config.yaml>
  signalbox --version | --help";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match args[..] {
        ["--version" | "-V"] => {
            println!("signalbox {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            Ok(())
        }
        ["check", path] => load(path).map(|_| println!("ok")),
        // For after a backup was restored: components then wait until an operator accepts it.
        ["restored", path] => load(path).and_then(|config| store(&config.storage)?.renew()),
        ["run", path] => run(path),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

fn load(path: &str) -> Result<Config, String> {
    let env = |name: &str| std::env::var(name).ok();
    let text = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    signalbox::config::load(&text, &env).map_err(|problems| format!("{path}:\n{problems}"))
}

fn run(path: &str) -> Result<(), String> {
    let config = load(path)?;
    let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
    runtime.block_on(serve(config))
}

async fn serve(config: Config) -> Result<(), String> {
    let tracer = match &config.tracing {
        Some(tracing) => Tracer::start("signalbox", env!("CARGO_PKG_VERSION"), tracing)
            .map_err(|error| error.to_string())?,
        None => Tracer::off(),
    };
    // First, as it makes sure that no other signalbox runs here.
    let store = store(&config.storage)?;
    let times = Times::default();
    let deletions = Deletions::default();
    let (settings, storage) = (&config.stationmaster, &config.storage);
    let opened = Guard::open_removing("signalbox", settings, storage, times, &deletions).await;
    let (guard, follow) = opened.map_err(|error| error.to_string())?;
    let me = guard.identity();
    // stationmaster needs it to know signalbox, and components to know that something is from here.
    eprintln!("{} has the public key {}", me.name, me.key.public());
    tokio::spawn(follow);
    let mut asked = vec![
        ("stationmaster", config.stationmaster.url.to_string()),
        ("goodshed", config.goodshed),
    ];
    asked.extend(config.logbook.map(|at| ("logbook", at)));
    let asked: Vec<(&str, &str)> = asked.iter().map(|(own, at)| (*own, at.as_str())).collect();
    let state = State::open(store, guard, &config.registry, &config.roundhouse, times)?;
    let state = Arc::new(state.asking(&asked)?.removing(deletions));
    let server = Server::bind(config.listen, state, tracer.clone())
        .await
        .map_err(|error| format!("cannot listen: {error}"))?;
    // Installed before saying we are listening; until then a signal ends the process.
    let (mut hang_up, mut end) = process::signals().map_err(|error| error.to_string())?;
    let address = server.local_addr().map_err(|error| error.to_string())?;
    eprintln!("listening on {address}");
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(server.run_until(async {
        let _ = stopped.await;
    }));
    loop {
        tokio::select! {
            () = hang_up.asked() => eprintln!("a change of the config needs a restart"),
            () = end.asked() => break,
        }
    }
    eprintln!("stopping");
    let _ = stop.send(());
    let finish = async {
        let _ = server.await;
        // After the last spans have ended.
        tracer.flush().await;
    };
    end.finish(finish, "cutting off requests that still run")
        .await;
    Ok(())
}
