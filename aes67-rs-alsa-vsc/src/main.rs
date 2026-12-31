/*
 *  Copyright (C) 2026 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

mod logging;

use aes67_rs::utils::{lock_memory, prevent_deep_c_state};
use aes67_rs_alsa_vsc::{aliases, config::AlsaOptions, device::AlsaBackend};
use aes67_rs_vsc_io::handler::MatrixIoHandler;
use aes67_rs_vsc_management_agent::{
    AppInfo, ManagementAgentOptions,
    config::{AppConfig, Args},
    init_management_agent,
};
use std::{net::IpAddr, time::Duration};
use tosub::Subsystem;
use tracing::info;

#[tokio::main(flavor = "current_thread")]
async fn main() -> miette::Result<()> {
    dotenvy::dotenv().ok();
    logging::init();

    let args = Args::get();

    let app_id = "aes67-alsa-vsc".to_owned();
    let config = AppConfig::load(&args.config).await?;
    let mut alsa = AlsaOptions::load(&args.config)?;
    let alias_file = alsa
        .alias_file
        .get_or_insert_with(|| args.data_dir.join("alsa-aliases.conf"));
    // a link to it may exist in the system's ALSA configuration, which must never dangle
    if !alias_file.exists()
        && let Err(e) = aliases::write_atomically(alias_file, &aliases::without_card())
    {
        tracing::warn!("Could not create {}: {e}", alias_file.display());
    }

    info!("Starting {} …", app_id);

    let _guard = prevent_deep_c_state()?;
    lock_memory();

    let app_idc = app_id.clone();

    let _ = tosub::build_root(app_id.clone())
        .catch_signals()
        .with_timeout(Duration::from_secs(5))
        .start(|subsys| async move { run(subsys, app_idc, args, config, alsa).await })
        .await?;

    info!("{} stopped.", app_id);

    drop(_guard);

    Ok(())
}

async fn run(
    subsys: Subsystem,
    id: String,
    args: Args,
    config: AppConfig,
    alsa: AlsaOptions,
) -> miette::Result<()> {
    let io_handler = MatrixIoHandler::new(&subsys, AlsaBackend::new(alsa));

    init_management_agent(
        &subsys,
        AppInfo {
            id,
            version: env!("CARGO_PKG_VERSION"),
            libraries: include_str!(concat!(env!("OUT_DIR"), "/libraries.json")),
            license_texts: include_str!(concat!(env!("OUT_DIR"), "/license-texts.json")),
            std_licenses: include_bytes!(concat!(env!("OUT_DIR"), "/std-licenses.html.gz")),
        },
        config
            .web_ui
            .bind_address
            .unwrap_or(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)),
        config.web_ui.port,
        args.data_dir,
        io_handler,
        ManagementAgentOptions { nmos: true },
    )
    .await?;

    subsys.shutdown_requested().await;

    Ok(())
}
