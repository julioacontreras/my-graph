//! The default row limit of the server, from the memory it may use.

use std::fs;
use std::path::Path;

/// Memory for each row a clause keeps. Measured with 2 million rows, at the
/// peak: 150 to 450 bytes for rows of one to seven variables, 840 for groups.
/// Rows with long strings or lists take more.
const BYTES_PER_ROW: u64 = 1024;

/// Assumed where the memory is unknown, as outside Linux.
const UNKNOWN: u64 = 4 << 30;

/// Rows that half of the memory can hold. The other half is for the graph.
pub fn default_max_rows() -> usize {
    rows_for(memory(Path::new("/")).unwrap_or(UNKNOWN))
}

fn rows_for(bytes: u64) -> usize {
    usize::try_from(bytes / 2 / BYTES_PER_ROW).unwrap_or(usize::MAX).max(10_000)
}

/// The least of the memory of the machine and the limits of the control groups
/// (containers, services) of this process. `root` is `/`, except in tests.
fn memory(root: &Path) -> Option<u64> {
    let read = |path: &str| fs::read_to_string(root.join(path)).ok();
    // a file with a number, or with `max` when there is no limit
    let limit = |path: String| read(&path)?.trim().parse().ok();
    let machine = read("proc/meminfo").and_then(|s| {
        let kib = s.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.trim().strip_suffix("kB")?;
        kib.trim().parse::<u64>().ok()?.checked_mul(1024)
    });
    let mut least = machine;
    for line in read("proc/self/cgroup").unwrap_or_default().lines() {
        // `0::/path` in version 2, `5:memory:/path` in version 1
        let mut fields = line.splitn(3, ':').skip(1);
        let (base, file) = match fields.next() {
            Some("") => ("sys/fs/cgroup", "memory.max"),
            Some(c) if c.split(',').any(|c| c == "memory") => ("sys/fs/cgroup/memory", "memory.limit_in_bytes"),
            _ => continue,
        };
        // the limits of the groups around it apply too
        for group in Path::new(fields.next().unwrap_or("/")).ancestors() {
            let group = group.to_string_lossy();
            let bytes: Option<u64> = limit(format!("{base}/{}/{file}", group.trim_matches('/')));
            least = least.into_iter().chain(bytes).min();
        }
    }
    least
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// The memory found with these files.
    fn with(files: &[(&str, &str)]) -> Option<u64> {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        memory(dir.path())
    }

    #[test]
    fn the_least_limit_counts() {
        let machine = ("proc/meminfo", "MemTotal:       16777216 kB\nMemFree:  1 kB\n");
        assert_eq!(with(&[]), None);
        assert_eq!(with(&[machine]), Some(16 * GIB));
        let v2 = ("proc/self/cgroup", "0::/\n");
        assert_eq!(with(&[machine, v2, ("sys/fs/cgroup/memory.max", "4294967296\n")]), Some(4 * GIB));
        assert_eq!(with(&[machine, v2, ("sys/fs/cgroup/memory.max", "max\n")]), Some(16 * GIB));
        // a service inside a limited group
        let service = ("proc/self/cgroup", "0::/system.slice/db.service\n");
        let own = ("sys/fs/cgroup/system.slice/db.service/memory.max", "max\n");
        let outer = ("sys/fs/cgroup/system.slice/memory.max", "2147483648\n");
        assert_eq!(with(&[machine, service, own, outer]), Some(2 * GIB));
        // version 1 has a huge number instead of `max`
        let v1 = ("proc/self/cgroup", "4:cpu,cpuacct:/x\n3:memory:/docker/abc\n");
        let none = ("sys/fs/cgroup/memory/docker/abc/memory.limit_in_bytes", "9223372036854771712\n");
        let some = ("sys/fs/cgroup/memory/memory.limit_in_bytes", "1073741824\n");
        assert_eq!(with(&[machine, v1, none]), Some(16 * GIB));
        assert_eq!(with(&[machine, v1, none, some]), Some(GIB));
    }

    #[test]
    fn rows_fit_in_half_of_the_memory() {
        assert_eq!(rows_for(4 * GIB), 2 * 1024 * 1024);
        assert_eq!(rows_for(0), 10_000);
        assert!(default_max_rows() >= 10_000);
    }
}
