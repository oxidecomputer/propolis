// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use anyhow::{anyhow, Context, Result};
use iddqd::IdHashMap;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use toml::map::Map;

use helios_rot::{DynHeliosRot, HeliosOsRot, HeliosRotMock};
use oxide_rot::{ipcc::OxideRotIpcc, mock::OxideRotMock, OxideRot};
use vm_attest::{Measurement, VmInstanceConf};
use vm_attest::{Request, Response, VmInstanceAttester, VmInstanceRot};

use crate::config::{
    Config, FileConfig, HeliosRotAttestBackend, HeliosRotAttestConfig,
    OxideRotAttestBackend, OxideRotAttestConfig, VmInstanceConfig, VsockDevice,
};
use propolis::vsock::proxy::VsockPortMapping;

const MAX_LINE_LENGTH: usize = 1024;
const ATTEST_PORT: u32 = 605;

pub fn get_sockaddr_from_vsock_mapping(
    device: &VsockDevice,
) -> Result<SocketAddr> {
    let port_mappings: IdHashMap<&VsockPortMapping> =
        device.port_mappings.iter().collect();

    Ok(*port_mappings
        .get(&ATTEST_PORT)
        .with_context(|| format!("get port mapping for port {ATTEST_PORT}"))?
        .addr())
}

pub fn get_path_for_boot_device(
    cfg: &Config,
    log: &slog::Logger,
) -> Result<Option<PathBuf>> {
    slog::info!(log, "get_file_path_for_block_device");

    slog::debug!(log, "boot_order: {:?}", cfg.main.boot_order);

    // TODO: handle default boot order (somehow?)
    let boot_order = match cfg.main.boot_order.as_ref() {
        Some(b) => b,
        None => {
            slog::info!(
                log,
                "no boot_order provided: cannot calculate boot disk digest"
            );
            return Ok(None);
        }
    };

    slog::debug!(log, "boot_order: {boot_order:?}");

    let boot_devname = boot_order[0].clone();
    slog::debug!(log, "boot device name: {boot_devname}");
    let boot_dev = cfg
        .devices
        .get(&boot_devname)
        .ok_or(anyhow!("could not find boot device {boot_devname}"))?;
    let backend_name = boot_dev
        .options
        .get("block_dev")
        .ok_or(anyhow!("couldn't find block_dev for boot disk"))?
        .as_str()
        .ok_or(anyhow!(
            "block_dev for boot device \"{boot_devname}\" is not a string"
        ))?;
    let backend = cfg
        .block_devs
        .get(backend_name)
        .ok_or(anyhow!("block_dev {backend_name} not found in cfg"))?;

    match &backend.bdtype as &str {
        "file" => {
            let map = Map::from_iter(backend.options.clone());
            let file_cfg: FileConfig =
                map.try_into().context("map backend options to FileConfig")?;
            slog::debug!(log, "FileConfig: {file_cfg:?}");
            Ok(Some(PathBuf::from(file_cfg.path)))
        }
        _ => todo!("handle non-file backends: crucible?"),
    }
}

pub fn helios_rot_from_cfg(
    cfg: &HeliosRotAttestConfig,
) -> Result<Box<dyn DynHeliosRot>> {
    Ok(match cfg.backend {
        HeliosRotAttestBackend::Mock => {
            let cert_chain_path = cfg.cert_chain_path.as_ref().context(
                "cert_chain_path required for Helios RoT mock backend",
            )?;
            let alias_key_path = cfg.alias_key_path.as_ref().context(
                "alias_key_path required for Helios RoT mock backend",
            )?;

            Box::new(
                HeliosRotMock::load(cert_chain_path, alias_key_path)
                    .context("HeliosRotMock load artifacts")?,
            )
        }
        HeliosRotAttestBackend::Os => Box::new(HeliosOsRot::default()),
    })
}

pub fn oxide_rot_from_cfg(
    cfg: &OxideRotAttestConfig,
) -> Result<Box<dyn OxideRot + Send + Sync>> {
    Ok(match cfg.backend {
        OxideRotAttestBackend::Mock => {
            let cert_chain_path = cfg
                .cert_chain_path
                .as_ref()
                .context("pki_path required for mock backend")?;
            let log_path = cfg
                .log_path
                .as_ref()
                .context("log_path required for mock backend")?;
            let alias_key_path = cfg
                .alias_key_path
                .as_ref()
                .context("alias_key_path required for mock backend")?;
            Box::new(
                OxideRotMock::load(cert_chain_path, log_path, alias_key_path)
                    .context("OxideRotMock load artifacts")?,
            )
        }
        OxideRotAttestBackend::Ipcc => Box::new(OxideRotIpcc::new()),
    })
}

// TODO: size this appropriately
const DIGEST_READER_BUF_SIZE: usize = 1024 * 1024 * 100;

pub fn measure_boot_disk(
    boot_disk: &PathBuf,
    log: &slog::Logger,
) -> Result<Measurement> {
    slog::info!(&log, "calc boot digest for path: {}", boot_disk.display());
    let file = File::open(boot_disk).context("open boot_disk image file")?;

    let mut digest = Sha256::new();
    // TODO: BufReader is probably unnecessary / overkill
    let mut reader = BufReader::with_capacity(DIGEST_READER_BUF_SIZE, file);

    loop {
        let buf = reader.fill_buf().context("read next boot_disk block")?;
        let byte_count = buf.len();

        if byte_count != 0 {
            slog::debug!(log, "bytes read from boot_disk: {byte_count}");
            digest.update(&buf[..byte_count]);
            reader.consume(byte_count);
        } else {
            break;
        }
    }

    Ok(Measurement::Sha256(digest.finalize().into()))
}

pub fn run_measure_boot_disk(
    boot_disk: &PathBuf,
    log: &slog::Logger,
    uuid: uuid::Uuid,
    project: uuid::Uuid,
    silo: uuid::Uuid,
    vm_instance_conf: &Arc<Mutex<Option<VmInstanceConf>>>,
) {
    let result = measure_boot_disk(boot_disk, log);
    match vm_instance_conf.lock() {
        Ok(mut c) => match result {
            Ok(boot_digest) => {
                *c = Some(VmInstanceConf {
                    uuid,
                    project,
                    silo,
                    boot_digest: Some(boot_digest),
                });
                slog::info!(log, "VmInstanceConf: {c:?}");
            }
            Err(e) => {
                *c = Some(VmInstanceConf {
                    uuid,
                    project,
                    silo,
                    boot_digest: None,
                });
                slog::error!(log, "error measuring boot disk: {e}");
            }
        },
        Err(_) => todo!("lock poisoned"),
    }
}

//
pub fn populate_vm_instance_config(
    vm_instance_conf: &Arc<Mutex<Option<vm_attest::VmInstanceConf>>>,
    config: &Config,
    vm_instance_config: &VmInstanceConfig,
    log: &slog::Logger,
) -> Result<()> {
    let project = uuid::Uuid::parse_str(&vm_instance_config.project_uuid)
        .context("Parse project UUID string")?;
    let silo = uuid::Uuid::parse_str(&vm_instance_config.project_uuid)
        .context("Parse project UUID string")?;
    let uuid = uuid::Uuid::parse_str(&vm_instance_config.instance_uuid)
        .context("Parse UUID string")?;

    match vm_instance_conf.lock() {
        Ok(mut c) => {
            if let Some(ref boot_digest) = vm_instance_config.boot_digest {
                let boot_digest = boot_digest
                    .parse()
                    .context("Measurement from config file")?;
                *c = Some(vm_attest::VmInstanceConf {
                    uuid,
                    project,
                    silo,
                    boot_digest: Some(boot_digest),
                });
                slog::info!(
                    log,
                    "VmInstanceConf w/ boot_digest from config: {c:?}"
                );
            } else {
                let path = get_path_for_boot_device(config, log)
                    .context("filed to get path for boot device")?;
                match path {
                    Some(path) => {
                        if !path.exists() {
                            return Err(anyhow::anyhow!(
                                "boot device file does not exist"
                            ));
                        }

                        let log_measure = log.clone();
                        // boot disk digest calculation
                        let conf_lock = vm_instance_conf.clone();
                        std::thread::spawn(move || {
                            run_measure_boot_disk(
                                &path,
                                &log_measure,
                                uuid,
                                project,
                                silo,
                                &conf_lock,
                            );
                        });
                    }
                    None => {
                        *c = Some(vm_attest::VmInstanceConf {
                            uuid,
                            project,
                            silo,
                            boot_digest: None,
                        });
                        slog::info!(
                            log,
                            "VmInstanceConf no path for boot disk: {c:?}"
                        );
                    }
                }
            }
        }
        Err(_) => todo!("lock poisoned"),
    }

    Ok(())
}

// TODO: this should be async, will probably require some tokio magic like
// `tokio::net::TcpListener` instead of the `TcpListener`
// TODO: this duplicates code that's now in the propolis lib:
// `lib/propolis/src/attestation/server.rs`, use that instead
pub fn run_server(
    log: &slog::Logger,
    helios_rot: Box<dyn DynHeliosRot>,
    oxide_rot: Box<dyn OxideRot + Send + Sync>,
    listener: TcpListener,
    conf: Arc<Mutex<Option<VmInstanceConf>>>,
) -> Result<()> {
    slog::info!(log, "starting attestation server, bound to: {listener:?}");

    let mut msg = String::new();
    let rot = VmInstanceRot::new(helios_rot, oxide_rot);
    for client in listener.incoming() {
        slog::info!(log, "new client connected");

        // create `BufReader` w/ capacity & `take` reader w/ same limit
        let reader = BufReader::with_capacity(MAX_LINE_LENGTH, client?);
        let mut limited_reader = reader.take(MAX_LINE_LENGTH as u64);

        slog::info!(log, "LISTENING");

        loop {
            let bytes_read = limited_reader.read_line(&mut msg)?;

            if bytes_read == 0 {
                break;
            }

            // Check if the limit was hit and a newline wasn't found
            if bytes_read == MAX_LINE_LENGTH && !msg.ends_with('\n') {
                slog::warn!(
                    log,
                    "Error: Line length exceeded the limit of {} bytes.",
                    MAX_LINE_LENGTH
                );
                let response = Response::Error("Request too long".to_string());
                let mut response = serde_json::to_string(&response)?;
                response.push('\n');
                slog::info!(log, "sending error response: {response}");
                limited_reader
                    .get_mut()
                    .get_mut()
                    .write_all(response.as_bytes())?;
                break;
            }

            slog::debug!(log, "JSON received: {msg}");

            let result: Result<Request, serde_json::Error> =
                serde_json::from_str(&msg);
            // send error response if we fail to deserialize the request
            let request = match result {
                Ok(q) => q,
                Err(e) => {
                    let response = Response::Error(e.to_string());
                    let mut response = serde_json::to_string(&response)?;
                    response.push('\n');
                    limited_reader
                        .get_mut()
                        .get_mut()
                        .write_all(response.as_bytes())?;
                    break;
                }
            };

            let response = match conf.lock() {
                // successfully got the lock
                Ok(c) => match c.deref().as_ref() {
                    // VmInstanceConf is ready / has been set
                    Some(conf) => {
                        let response = match request {
                            Request::Attest(q) => {
                                slog::debug!(
                                    log,
                                    "qualifying data received w/ Attest
                                    request: {q:?}"
                                );
                                let res = tokio::runtime::Handle::current()
                                    .block_on(rot.attest(conf, &q));
                                match res {
                                    Ok(a) => Response::Attest(a),
                                    Err(e) => Response::Error(e.to_string()),
                                }
                            }
                            Request::Attest2(q) => {
                                slog::debug!(
                                    log,
                                    "qualifying data received w/ Attest2
                                    request: {q:?}"
                                );
                                let res = tokio::runtime::Handle::current()
                                    .block_on(rot.attest2(conf, &q));
                                match res {
                                    Ok(a) => Response::Attest2(a),
                                    Err(e) => Response::Error(e.to_string()),
                                }
                            }
                        };

                        let mut response = serde_json::to_string(&response)?;
                        response.push('\n');
                        response
                    }
                    // VmInstanceConf is not ready / has not been set
                    None => {
                        slog::info!(log, "VmInstanceConf not ready");
                        let response = Response::Error(
                            "VmInstanceConf not ready".to_string(),
                        );
                        let mut response = serde_json::to_string(&response)?;
                        response.push('\n');
                        response
                    }
                },
                // error getting the lock
                Err(_) => {
                    // TODO: what is this?
                    slog::warn!(log, "mutex poisoned");
                    let response =
                        Response::Error("Internal Error".to_string());
                    let mut response = serde_json::to_string(&response)?;
                    response.push('\n');
                    response
                }
            };

            slog::debug!(log, "sending response: {response}");
            limited_reader
                .get_mut()
                .get_mut()
                .write_all(response.as_bytes())?;
            msg.clear();
        }
    }

    Ok(())
}
