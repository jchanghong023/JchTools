use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Duration;

const RETENTION: Duration = Duration::from_mins(20);
const HEADER: &str = "timestamp_utc,cpu_percent,memory_percent,physical_disk_number,disk_busy_percent,disk_read_MiB_per_s,disk_write_MiB_per_s\n";

#[derive(Default)]
pub(crate) struct Disk {
    pub(crate) number: u32,
    pub(crate) busy: Option<f64>,
    pub(crate) read: Option<f64>,
    pub(crate) write: Option<f64>,
}

pub(crate) struct Sample {
    pub(crate) at: DateTime<Utc>,
    pub(crate) cpu: Option<f64>,
    pub(crate) memory: Option<f64>,
    pub(crate) disks: Vec<Disk>,
}

struct Metric(Option<f64>);
impl fmt::Display for Metric {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.filter(|value| value.is_finite()) {
            Some(value) => write!(formatter, "{value:.3}"),
            None => formatter.write_str("N/A"),
        }
    }
}

impl Sample {
    fn csv(&self) -> Result<String, fmt::Error> {
        let timestamp = self.at.to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut text = String::with_capacity(128 * self.disks.len().max(1));
        if self.disks.is_empty() {
            writeln!(
                text,
                "{timestamp},{},{},N/A,N/A,N/A,N/A",
                Metric(self.cpu),
                Metric(self.memory)
            )?;
        } else {
            for disk in &self.disks {
                writeln!(
                    text,
                    "{timestamp},{},{},{},{},{},{}",
                    Metric(self.cpu),
                    Metric(self.memory),
                    disk.number,
                    Metric(disk.busy),
                    Metric(disk.read),
                    Metric(disk.write),
                )?;
            }
        }
        Ok(text)
    }
}

struct Entry {
    elapsed: Duration,
    csv: String,
}

pub(crate) struct Window {
    entries: VecDeque<Entry>,
}

impl Window {
    pub(crate) fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(601),
        }
    }

    /// 使用单调时钟淘汰，不因系统校时导致历史无限积累；边界时刻仍在窗口中。
    pub(crate) fn record(
        &mut self,
        elapsed: Duration,
        sample: &Sample,
        path: &Path,
    ) -> io::Result<()> {
        let csv = sample.csv().map_err(io::Error::other)?;
        self.entries.push_back(Entry { elapsed, csv });
        let cutoff = elapsed.saturating_sub(RETENTION);
        while self
            .entries
            .front()
            .is_some_and(|entry| entry.elapsed < cutoff)
        {
            self.entries.pop_front();
        }
        // 同一文件原位更新，不产生历史分卷、临时输出或后备目录。
        let mut writer = BufWriter::new(File::create(path)?);
        writer.write_all(HEADER.as_bytes())?;
        for entry in &self.entries {
            writer.write_all(entry.csv.as_bytes())?;
        }
        writer.flush()
    }
}

#[cfg(test)]
mod tests;
