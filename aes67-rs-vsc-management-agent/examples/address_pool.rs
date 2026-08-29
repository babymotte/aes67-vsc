use aes67_rs_vsc_management_agent::multicast_addr_pool::{
    AddressPair, MulticastAddrPoolApi, MulticastAddressPool,
};
use std::{ops::ControlFlow, thread};
use tokio::sync::mpsc;
use tosub::SubsystemHandle;
use tracing::info;
use worterbuch_client::while_select;

#[tokio::main(flavor = "current_thread")]
async fn main() -> miette::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    tosub::build_default_root("multicast-address-pool")
        .start(run)
        .await?;

    Ok(())
}

async fn run(subsys: SubsystemHandle) -> miette::Result<()> {
    let api = MulticastAddressPool::create(&subsys, 192, 193);

    let mut stdin_rx = read_stdin();

    while_select! {
        biased;
        _ = subsys.shutdown_requested() => break,
        command = stdin_rx.recv() => evaluate_command(command, &api).await?,
    }

    Ok(())
}

fn read_stdin() -> tokio::sync::mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel(32);

    thread::spawn(move || {
        let mut lines = std::io::stdin().lines();

        loop {
            match lines.next() {
                Some(Ok(line)) => {
                    if tx.blocking_send(line).is_err() {
                        break;
                    }
                }
                Some(Err(e)) => {
                    eprintln!("Error reading line: {}", e);
                    break;
                }
                None => break,
            }
        }
    });

    rx
}

async fn evaluate_command(
    command: Option<String>,
    api: &MulticastAddrPoolApi,
) -> miette::Result<ControlFlow<()>> {
    match command.as_deref() {
        Some("get") => {
            let address_pair = api.get().await?;
            info!("Got address pair: {:?}", address_pair);
        }
        Some(cmd) if cmd.starts_with("commit ") => {
            if let Some((primary, secondary)) = parse_address_pair(cmd) {
                let result = api.commit(AddressPair { primary, secondary }).await?;
                info!("Commit result: {:?}", result);
            } else {
                info!("Invalid commit command. Usage: commit <primary> <secondary>");
            }
        }
        Some(cmd) if cmd.starts_with("release ") => {
            if let Some((primary, secondary)) = parse_address_pair(cmd) {
                let result = api.release(AddressPair { primary, secondary }).await?;
                info!("Release result: {:?}", result);
            } else {
                info!("Invalid release command. Usage: release <primary> <secondary>");
            }
        }
        Some(cmd) => {
            info!("Unknown command: {:?}", cmd);
        }
        None => {
            return Ok(ControlFlow::Break(()));
        }
    }

    Ok(ControlFlow::Continue(()))
}

fn parse_address_pair(s: &str) -> Option<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
    let mut addresses = s.split(' ').skip(1).filter_map(|s| s.parse().ok());
    let primary = addresses.next()?;
    let secondary = addresses.next()?;
    Some((primary, secondary))
}
