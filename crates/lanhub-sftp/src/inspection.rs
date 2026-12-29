//! Manual, read-only inbox checks. No SSH shell, listing, mount or write probe.
use super::*;
use std::time::Instant;

fn capacity(block: u64, total: u64, available: u64) -> Result<Value> {
    ensure!(
        block > 0 && total > 0 && available <= total,
        "服务端容量无效"
    );
    let total = block.checked_mul(total).context("服务端容量超出范围")?;
    Ok(json!({"total":total,"available":block*available}))
}

impl Sftp<'_> {
    /// OpenSSH PROTOCOL §4.4. Use f_frsize, not the preferred I/O size, and
    /// f_bavail, not blocks reserved for the administrator.
    fn capacity_at(&mut self, path: &str) -> Result<Value> {
        if !self.wire.statvfs {
            return Ok(Value::Null);
        }
        let mut body = Vec::new();
        string(&mut body, b"statvfs@openssh.com");
        body.extend(path_field(path)?);
        let mut packet = self.wire.request(200, body)?;
        packet.expect(201)?;
        let mut fields = [0u64; 11];
        for field in &mut fields {
            *field = packet.u64()?;
        }
        capacity(fields[1], fields[2], fields[4])
    }

    pub(super) fn inspect_folder(&mut self, raw: &str) -> Result<Value> {
        let path = self.folder(raw)?;
        let parent = self.walk_dir(&path, false)?;
        let mut report = json!({"path":path,"volumePath":parent,"exists":parent==path});
        // Servers without an extension, or returning a status in place of
        // capacity, can still report an authenticated, usable connection.
        match self.capacity_at(&parent) {
            Ok(volume) => report["volume"] = volume,
            Err(e) => report["capacityError"] = json!(e.to_string()),
        }
        Ok(report)
    }
}

pub fn inspect_inbox(device: &Value) -> Result<Value> {
    let endpoint = resolve(device)?;
    let started = Instant::now();
    let mut session = Sftp::connect_pinned(device, &endpoint, None)?;
    let elapsed = started.elapsed().as_millis() as u64;
    let mut report = session.inspect_folder(target_folder(device)?)?;
    report["endpoint"] = json!(endpoint);
    report["handshakeMs"] = json!(elapsed);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn usable_blocks_include_zero_and_exclude_invalid_counters() {
        assert_eq!(capacity(4096, 1024, 0).unwrap()["available"], 0);
        assert_eq!(capacity(4096, 1024, 10).unwrap()["available"], 40960);
        for counters in [(0, 20, 1), (512, 4, 5), (4096, u64::MAX, 1)] {
            assert!(capacity(counters.0, counters.1, counters.2).is_err());
        }
    }
}
