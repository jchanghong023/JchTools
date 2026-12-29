use chrono::{DateTime, SecondsFormat, Utc};
use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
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
    prior: Option<Vec<(Duration, String)>>,
}

impl Window {
    pub(crate) fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(601),
            prior: None,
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
        if self.prior.is_none() {
            self.prior = Some(read_csv(path, sample.at, elapsed)?);
        } else if let Some(prior) = &mut self.prior {
            prior.retain(|(expires, _)| elapsed <= *expires);
        }
        write_csv(path, |writer| {
            writer.write_all(HEADER.as_bytes())?;
            for (_, row) in self.prior.iter().flatten() {
                writer.write_all(row.as_bytes())?;
                writer.write_all(b"\n")?;
            }
            for entry in &self.entries {
                writer.write_all(entry.csv.as_bytes())?;
            }
            Ok(())
        })
    }
}

fn read_csv(
    path: &Path,
    now: DateTime<Utc>,
    elapsed: Duration,
) -> io::Result<Vec<(Duration, String)>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut lines = BufReader::new(file).lines();
    let Some(header) = lines.next().transpose()? else {
        return Ok(Vec::new());
    };
    if header != HEADER.trim_end() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "现有文件不是系统压力 CSV"));
    }
    let mut prior = Vec::new();
    for line in lines {
        let line = line?;
        let timestamp = line
            .split_once(',')
            .and_then(|(value, _)| DateTime::parse_from_rfc3339(value).ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "现有 CSV 的采样时间无效"))?;
        // 只在载入时计算一次年龄，排除回拨后的未来记录；之后只看单调时钟。
        let Ok(age) = (now - timestamp.to_utc()).to_std() else {
            continue;
        };
        if let Some(remaining) = RETENTION.checked_sub(age) {
            prior.push((elapsed + remaining, line));
        }
    }
    Ok(prior)
}

fn write_csv(path: &Path, write_csv: impl FnOnce(&mut BufWriter<&mut File>) -> io::Result<()>) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(temporary.as_file_mut());
        write_csv(&mut writer)?;
        writer.flush()?;
    }
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests;
