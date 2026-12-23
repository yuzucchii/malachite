//! `xcrun simctl`: the list of devices, boot and shutdown.
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use tokio::io::AsyncReadExt as _;

use crate::process::Process;
use crate::{Device, DeviceState, Family};

const XCRUN: &str = "/usr/bin/xcrun";

pub(crate) enum Error {
    /// Xcode or `simctl` is not there.
    Missing(String),
    Failed(String),
}

impl Error {
    pub fn text(self) -> String {
        match self {
            Self::Missing(s) | Self::Failed(s) => s,
        }
    }
}

async fn run(args: &[&str], limit: Duration) -> Result<Vec<u8>, Error> {
    let mut all = vec!["simctl"];
    all.extend_from_slice(args);
    let what = format!("simctl {}", args.first().copied().unwrap_or(""));
    let mut process = Process::spawn(Path::new(XCRUN), &all, &what, Some(limit))
        .map_err(|e| Error::Missing(format!("xcrun could not be started: {e}")))?;
    let (Some(mut out), Some(mut err)) = (process.child.stdout.take(), process.child.stderr.take()) else {
        return Err(Error::Failed(format!("{what}: no output pipes")));
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let done = tokio::time::timeout(limit, async {
        tokio::try_join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr))?;
        process.wait().await
    })
    .await;
    let status = match done {
        Ok(status) => status.map_err(|e| Error::Failed(format!("{what}: {e}")))?,
        Err(_) => {
            process.stop().await;
            return Err(Error::Failed(format!("{what} did not finish in {} s", limit.as_secs())));
        }
    };
    if status.success() {
        return Ok(stdout);
    }
    let said = String::from_utf8_lossy(&stderr).trim().to_owned();
    // What xcrun says without Xcode or with only the command line tools.
    if said.contains("unable to find utility") || said.contains("active developer path") {
        Err(Error::Missing(said))
    } else {
        Err(Error::Failed(format!("{what}: {said}")))
    }
}

#[derive(Deserialize)]
struct Listing {
    devicetypes: Vec<DeviceType>,
    runtimes: Vec<Runtime>,
    devices: HashMap<String, Vec<RawDevice>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceType {
    identifier: String,
    name: String,
    product_family: String,
}

#[derive(Deserialize)]
struct Runtime {
    identifier: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawDevice {
    udid: String,
    name: String,
    state: String,
    #[serde(default)]
    is_available: bool,
    #[serde(default)]
    device_type_identifier: String,
}

fn parse(json: &[u8]) -> Result<Vec<Device>, String> {
    let listing: Listing = serde_json::from_slice(json).map_err(|e| format!("simctl's list could not be read: {e}"))?;
    let types: HashMap<_, _> = listing.devicetypes.iter().map(|t| (t.identifier.as_str(), t)).collect();
    let runtimes: HashMap<_, _> = listing.runtimes.iter().map(|r| (r.identifier.as_str(), r.name.as_str())).collect();
    let mut devices = Vec::new();
    for (runtime, list) in &listing.devices {
        for d in list.iter().filter(|d| d.is_available) {
            let Some(kind) = types.get(d.device_type_identifier.as_str()) else { continue };
            let family = match kind.product_family.as_str() {
                "iPhone" => Family::Phone,
                "iPad" => Family::Pad,
                _ => continue,
            };
            let state = match d.state.as_str() {
                "Booted" => DeviceState::Booted,
                "Booting" => DeviceState::Booting,
                "Shutting Down" => DeviceState::ShuttingDown,
                _ => DeviceState::Shutdown,
            };
            devices.push(Device {
                udid: d.udid.clone(),
                name: d.name.clone(),
                device_type: kind.name.clone(),
                runtime: runtimes.get(runtime.as_str()).map_or_else(|| runtime.clone(), |n| (*n).to_owned()),
                family,
                state,
            });
        }
    }
    devices.sort_by(|a, b| (a.family == Family::Pad, &b.runtime, &a.name, &a.udid).cmp(&(b.family == Family::Pad, &a.runtime, &b.name, &b.udid)));
    Ok(devices)
}

pub(crate) async fn list() -> Result<Vec<Device>, Error> {
    parse(&run(&["list", "--json"], Duration::from_secs(30)).await?).map_err(Error::Failed)
}

async fn state_of(udid: &str) -> Result<DeviceState, Error> {
    list().await?.into_iter().find(|d| d.udid == udid).map(|d| d.state).ok_or_else(|| Error::Failed("there is no such simulator".into()))
}

/// Returns when the device is booted (`simctl bootstatus` is not everywhere, so the list is polled).
pub(crate) async fn boot(udid: &str) -> Result<(), Error> {
    const LIMIT: Duration = Duration::from_secs(180);
    let asked = run(&["boot", udid], LIMIT).await;
    let start = tokio::time::Instant::now();
    loop {
        match (state_of(udid).await?, &asked) {
            // Also when it was booted already and `boot` said no to that.
            (DeviceState::Booted, _) => return Ok(()),
            (DeviceState::Booting, _) | (_, Ok(_)) if start.elapsed() < LIMIT => {}
            _ => return Err(asked.err().unwrap_or_else(|| Error::Failed("the simulator did not finish booting".into()))),
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

pub(crate) async fn shutdown(udid: &str) -> Result<(), Error> {
    match run(&["shutdown", udid], Duration::from_secs(60)).await {
        Ok(_) => Ok(()),
        // Shut down already is what was asked for.
        Err(e) => match state_of(udid).await? {
            DeviceState::Shutdown => Ok(()),
            _ => Err(e),
        },
    }
}

/// The booted device's locale, for example "es_CO".
pub(crate) async fn locale(udid: &str) -> Result<String, Error> {
    let out = run(&["spawn", udid, "defaults", "read", "-g", "AppleLocale"], Duration::from_secs(10)).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_available_phones_and_pads_are_listed() {
        let json = br#"{"devicetypes":[{"identifier":"p","name":"iPhone 17 Pro","productFamily":"iPhone"},{"identifier":"w","name":"Apple Watch","productFamily":"Apple Watch"}],
            "runtimes":[{"identifier":"r","name":"iOS 27.2"}],
            "devices":{"r":[{"udid":"1","name":"a","state":"Booted","isAvailable":true,"deviceTypeIdentifier":"p"},
                            {"udid":"2","name":"b","state":"Shutdown","isAvailable":false,"deviceTypeIdentifier":"p"},
                            {"udid":"3","name":"c","state":"Shutdown","isAvailable":true,"deviceTypeIdentifier":"w"}]}}"#;
        let devices = parse(json).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!((devices[0].udid.as_str(), devices[0].runtime.as_str(), devices[0].state), ("1", "iOS 27.2", DeviceState::Booted));
    }
}
