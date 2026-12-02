use std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration};

use serde::Deserialize;
use tokio::{fs, io::AsyncReadExt, sync::Mutex, time::Instant};

use super::{Error, command::CommandLine};

pub struct Playout {
    directory: tempfile::TempDir,
    inputs: BTreeMap<String, Control>,
}

struct Control {
    directory: PathBuf,
    state: Mutex<ControlState>,
}

struct ControlState {
    generation: u64,
    address: String,
    previous: String,
}

#[derive(Deserialize)]
struct Report {
    version: u8,
    generation: u64,
    applied: u64,
    state: String,
    result: String,
    packets: u64,
    bytes: u64,
    time_us: u64,
}

impl Playout {
    pub(super) async fn prepare(command: &mut CommandLine) -> Result<Option<Arc<Self>>, Error> {
        if command.playout.is_empty() {
            return Ok(None);
        }
        let directory = tokio::task::spawn_blocking(|| {
            tempfile::Builder::new()
                .prefix("castvane-playout-")
                .tempdir()
        })
        .await
        .map_err(|_| Error::Internal)?
        .map_err(|_| Error::Unavailable("playout directory could not be created"))?;
        let mut inputs = BTreeMap::new();
        for (index, id, address) in &command.playout {
            let path = directory.path().join(inputs.len().to_string());
            fs::create_dir(&path).await.map_err(|_| Error::Internal)?;
            command.args[*index] = path.to_str().ok_or(Error::Internal)?.to_owned();
            inputs.insert(
                id.clone(),
                Control {
                    directory: path,
                    state: Mutex::new(ControlState {
                        generation: 0,
                        address: super::command::sanitize(address),
                        previous: String::new(),
                    }),
                },
            );
        }
        Ok(Some(Arc::new(Self { directory, inputs })))
    }

    fn input(&self, id: &str) -> Result<&Control, Error> {
        self.inputs
            .get(id)
            .ok_or(Error::Missing("playout input not found"))
    }

    pub async fn status(&self, id: &str) -> Result<serde_json::Value, Error> {
        let control = self.input(id)?;
        let state = control.state.lock().await;
        let report = control.report().await?;
        let media = serde_json::json!({
            "state": if report.state == "running" {"running"} else {"idle"},
            "packet":report.packets,
            "time":report.time_us / 1_000_000,
            "size_kb":report.bytes / 1024
        });
        Ok(serde_json::json!({
            "id":id,"url":state.address,"stream":0,"queue":0,"aqueue":0,"dup":0,"drop":0,"enc":0,
            "looping":false,"duplicating":false,"gop":"none",
            "debug":{"state":report.state,"control_version":report.version,"generation":report.generation,
                     "applied":report.applied},
            "input":media,"output":media,
            "swap":{"url":"","status":report.result,"lasturl":state.previous,
                    "lasterror":match report.result.as_str() {
                        "incompatible" => "replacement stream parameters differ",
                        "unavailable" => "playout source is unavailable",
                        "invalid" => "invalid playout command",
                        _ => ""
                    }}
        }))
    }

    pub async fn change(&self, id: &str, address: Option<&str>) -> Result<(), Error> {
        let control = self.input(id)?;
        let mut state = control
            .state
            .try_lock()
            .map_err(|_| Error::Conflict("playout command is pending"))?;
        state.generation = state.generation.checked_add(1).ok_or(Error::Internal)?;
        let command = format!("{}\n{}\n", state.generation, address.unwrap_or_default());
        let next = control.directory.join("command.next");
        fs::write(&next, command)
            .await
            .map_err(|_| Error::Internal)?;
        fs::rename(&next, control.directory.join("command"))
            .await
            .map_err(|_| Error::Internal)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if let Ok(report) = control.report().await
                && report.generation == state.generation
                && report.result != "opening"
            {
                return match report.result.as_str() {
                    "ok" if report.applied == state.generation => {
                        if let Some(address) = address {
                            state.previous = std::mem::replace(
                                &mut state.address,
                                super::command::sanitize(address),
                            );
                        }
                        Ok(())
                    }
                    "incompatible" => Err(Error::Conflict("replacement stream parameters differ")),
                    "invalid" => Err(Error::Invalid("invalid playout command")),
                    _ => Err(Error::Unavailable("playout source is unavailable")),
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(Error::Unavailable(
            "playout command acknowledgement timed out",
        ))
    }

    pub(super) async fn keyframe_path(&self, id: &str) -> Result<PathBuf, Error> {
        let path = self.input(id)?.directory.join("keyframe.mkv");
        let meta = fs::metadata(&path)
            .await
            .map_err(|_| Error::Missing("playout keyframe is not available"))?;
        if !path.starts_with(self.directory.path())
            || !meta.is_file()
            || meta.len() > 2 * 1024 * 1024 + 65536
        {
            return Err(Error::Unavailable("invalid playout keyframe"));
        }
        Ok(path)
    }
}

impl Control {
    async fn report(&self) -> Result<Report, Error> {
        let file = fs::File::open(self.directory.join("status"))
            .await
            .map_err(|_| Error::Unavailable("playout status is not available"))?;
        let mut data = Vec::new();
        file.take(1025)
            .read_to_end(&mut data)
            .await
            .map_err(|_| Error::Internal)?;
        let report: Report = serde_json::from_slice(&data)?;
        if data.len() > 1024 || report.version != 1 {
            return Err(Error::Unavailable("unsupported playout status protocol"));
        }
        Ok(report)
    }
}
