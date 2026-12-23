//! Budget: derived from the hardware, overridable in `subzero/config.toml`.
//!
//! Defaults (owner decision): CPU = all cores; RAM = total − 4 GiB headroom;
//! GPU memory = 12 GiB assumed (unified memory: GPU allocations are part of
//! `phys_footprint`, so they are counted in RAM as well); disk unlimited.
//! Split: mlcd and the UI get a fixed reserve; every live agent owner gets an
//! equal share of the rest (its whole subtree counts).
//!
//! ## Core pool
//! "Core" owners (`Daemon(*)`, `Ui`, `SubZero`, `Cli`) draw from one shared pool
//! of [`CORE_RESERVE_MEM`] / [`CORE_RESERVE_CPU`]: each of them is given the
//! whole pool as its share, and [`violations`] also checks their *combined*
//! usage against it (attributed to the heaviest core owner). The reserve is
//! always carved out, even when no core owner is live, so agent shares do not
//! jump when the UI opens or closes.
//!
//! ## `config.toml`
//! ```toml
//! [budget]
//! cpu = 6            # cores (float ok)
//! mem = "12G"        # total RAM for everything sub-zero supervises
//! headroom = "4G"    # RAM left for the rest of the machine (when `mem` is unset)
//! gpu_mem = "12G"
//! disk = "100G"      # unset = unlimited
//! ```
//! Sizes accept `K`/`M`/`G`/`T` (binary, optional `i`/`B`: `12G` = `12GiB` = `12GB`),
//! decimals (`1.5G`) or plain integer bytes. The `BudgetOverrides` field names
//! (`cpu_cores`, `mem_bytes`, …) are accepted as aliases.

use mlc_protocol::subzero::*;
use std::collections::HashMap;
use std::path::Path;

pub const DEFAULT_HEADROOM: u64 = 4 << 30;
pub const DEFAULT_GPU_MEM: u64 = 12 << 30;
/// RAM reserved for mlcd + UI before agents are split.
pub const CORE_RESERVE_MEM: u64 = 1536 << 20;
pub const CORE_RESERVE_CPU: f32 = 1.0;
/// An agent's memory share is a limit only while the whole tree uses more than this much of its budget: with 40 agents
/// a share is a few hundred MB, and one build above it does no harm while the Mac has room.
pub const SHARES_COUNT_ABOVE: f64 = 0.85;
/// Smallest per-agent share, however many agents are live.
pub const MIN_SHARE_MEM: u64 = 256 << 20;
pub const MIN_SHARE_CPU: f32 = 0.5;

/// Key under which [`violations`] keeps the whole-tree CPU strike counter in
/// the caller's map (not a real owner: tags never contain NUL).
pub fn tree_strike_key() -> ProcOwner { ProcOwner::Other("\0tree".into()) }
/// Key for the combined core-pool CPU strike counter.
pub fn core_pool_strike_key() -> ProcOwner { ProcOwner::Other("\0core".into()) }

/// Whether `owner` draws from the core reserve.
pub fn is_core(owner: &ProcOwner) -> bool {
    matches!(owner, ProcOwner::Daemon(_) | ProcOwner::Ui | ProcOwner::SubZero | ProcOwner::Cli)
}

/// Whole-tree budget.
pub fn derive(hw: &Hardware, ov: &BudgetOverrides) -> Budget {
    let cpu_cores = ov.cpu_cores.filter(|c| c.is_finite() && *c > 0.0).unwrap_or(hw.cores.max(1) as f32);
    let headroom = ov.headroom_bytes.unwrap_or(DEFAULT_HEADROOM);
    let mem_bytes = ov.mem_bytes.filter(|m| *m > 0).unwrap_or_else(|| {
        let m = hw.mem_bytes.saturating_sub(headroom);
        // A machine smaller than the headroom: keep half of it rather than nothing.
        if m == 0 { hw.mem_bytes / 2 } else { m }
    });
    Budget {
        cpu_cores,
        mem_bytes,
        gpu_mem_bytes: ov.gpu_mem_bytes.unwrap_or(DEFAULT_GPU_MEM),
        disk_bytes: ov.disk_bytes,
    }
}

/// Per-owner shares for the currently live owners.
pub fn split(budget: &Budget, owners: &[ProcOwner]) -> HashMap<ProcOwner, Budget> {
    let reserve_mem = CORE_RESERVE_MEM.min(budget.mem_bytes);
    let reserve_cpu = CORE_RESERVE_CPU.min(budget.cpu_cores);
    let core_share = Budget {
        cpu_cores: reserve_cpu,
        mem_bytes: reserve_mem,
        gpu_mem_bytes: budget.gpu_mem_bytes,
        disk_bytes: budget.disk_bytes,
    };

    let mut agents: Vec<&ProcOwner> = owners.iter().filter(|o| !is_core(o)).collect();
    agents.sort_by_key(|o| o.tag());
    agents.dedup();
    let n = agents.len().max(1);
    let rest_mem = budget.mem_bytes.saturating_sub(reserve_mem);
    let rest_cpu = (budget.cpu_cores - reserve_cpu).max(0.0);
    let agent_share = Budget {
        cpu_cores: (rest_cpu / n as f32).max(MIN_SHARE_CPU),
        mem_bytes: (rest_mem / n as u64).max(MIN_SHARE_MEM),
        gpu_mem_bytes: budget.gpu_mem_bytes / n as u64,
        disk_bytes: budget.disk_bytes.map(|d| d / n as u64),
    };

    owners
        .iter()
        .map(|o| (o.clone(), if is_core(o) { core_share.clone() } else { agent_share.clone() }))
        .collect()
}

/// Aggregate usage from the table's live processes.
pub fn usage(hw: &Hardware, budget: &Budget, procs: &[&ProcInfo]) -> BudgetUsage {
    let live: Vec<&ProcInfo> = procs.iter().copied().filter(|p| is_live(p)).collect();
    let mut acc: HashMap<ProcOwner, (f32, u64, u32)> = HashMap::new();
    for p in &live {
        let e = acc.entry(p.owner.clone()).or_default();
        e.0 += sane_cpu(p.cpu_cores);
        e.1 = e.1.saturating_add(p.mem_bytes);
        e.2 += 1;
    }
    let owners: Vec<ProcOwner> = acc.keys().cloned().collect();
    let shares = split(budget, &owners);
    let mut per_owner: Vec<OwnerUsage> = acc
        .into_iter()
        .map(|(owner, (cpu, mem, n))| OwnerUsage {
            share: shares[&owner].clone(),
            owner,
            cpu_cores: cpu,
            mem_bytes: mem,
            procs: n,
        })
        .collect();
    per_owner.sort_by_key(|u| (!is_core(&u.owner), u.owner.tag()));
    BudgetUsage {
        hardware: hw.clone(),
        budget: budget.clone(),
        cpu_cores: per_owner.iter().map(|u| u.cpu_cores).sum(),
        mem_bytes: per_owner.iter().map(|u| u.mem_bytes).fold(0u64, u64::saturating_add),
        per_owner,
    }
}

fn is_live(p: &ProcInfo) -> bool { !matches!(p.state, ProcState::Exited { .. }) }

fn sane_cpu(c: f32) -> f32 { if c.is_finite() && c > 0.0 { c } else { 0.0 } }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resource {
    Mem,
    Cpu,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Violation {
    pub owner: ProcOwner,
    pub resource: Resource,
    /// Fraction over the share (0.25 = 25% over).
    pub over: f32,
    /// Heaviest process of that owner for this resource (enforcement target).
    pub worst: ProcKey,
    /// Only an agent's share of the cores: the process runs at a lower priority while it lasts and is never ended for it.
    pub soft: bool,
}

fn over_mem(used: u64, share: u64) -> Option<f32> {
    (used > share).then(|| used as f32 / share.max(1) as f32 - 1.0)
}

fn over_cpu(used: f32, share: f32) -> Option<f32> {
    (used > share).then(|| used / share.max(0.01) - 1.0)
}

/// Counts a CPU strike for `key` when `over` is Some, resets it otherwise.
/// Returns `over` once the strike count reached `sustain`.
fn strike(strikes: &mut HashMap<ProcOwner, u32>, key: &ProcOwner, over: Option<f32>, sustain: u32) -> Option<f32> {
    match over {
        Some(o) => {
            let n = strikes.entry(key.clone()).or_insert(0);
            *n = n.saturating_add(1);
            (*n >= sustain.max(1)).then_some(o)
        }
        None => {
            strikes.remove(key);
            None
        }
    }
}

/// Heaviest live process of `owner` for `res`.
fn worst_of(procs: &[&ProcInfo], owner: &ProcOwner, res: Resource) -> Option<ProcKey> {
    let it = procs.iter().filter(|p| is_live(p) && &p.owner == owner);
    match res {
        Resource::Mem => it.max_by_key(|p| (p.mem_bytes, std::cmp::Reverse(p.key))).map(|p| p.key),
        Resource::Cpu => it
            .max_by(|a, b| sane_cpu(a.cpu_cores).total_cmp(&sane_cpu(b.cpu_cores)).then(b.key.cmp(&a.key)))
            .map(|p| p.key),
    }
}

/// Heaviest owner among `cands` for `res`.
fn heaviest<'a>(cands: impl Iterator<Item = &'a OwnerUsage>, res: Resource) -> Option<&'a OwnerUsage> {
    match res {
        Resource::Mem => cands.max_by(|a, b| a.mem_bytes.cmp(&b.mem_bytes).then(b.owner.tag().cmp(&a.owner.tag()))),
        Resource::Cpu => cands.max_by(|a, b| a.cpu_cores.total_cmp(&b.cpu_cores).then(b.owner.tag().cmp(&a.owner.tag()))),
    }
}

/// Owners over their share. Also reports the whole tree exceeding the total
/// (attributed to the heaviest owner). CPU must stay over for `sustain_samples`
/// consecutive calls before it counts (callers keep the counter map).
///
/// An agent's shares give way to the Mac: its memory share counts only while the whole tree is over
/// [`SHARES_COUNT_ABOVE`] of its budget, and its share of the cores only lowers priority ([`Violation::soft`]). The
/// budgets of core owners, their pool and the whole tree always count.
///
/// At most one violation per (owner, resource); when several checks fire for
/// the same pair the largest `over` is kept. Sorted by owner tag, Mem before Cpu.
pub fn violations(
    usage: &BudgetUsage,
    procs: &[&ProcInfo],
    cpu_strikes: &mut HashMap<ProcOwner, u32>,
    sustain_samples: u32,
) -> Vec<Violation> {
    // (owner, resource) -> over, soft
    let mut found: Vec<(ProcOwner, Resource, f32, bool)> = Vec::new();
    let mut add = |owner: &ProcOwner, res: Resource, over: f32, soft: bool| {
        match found.iter_mut().find(|(o, r, ..)| o == owner && *r == res) {
            Some(e) => (e.2, e.3) = (e.2.max(over), e.3 && soft),
            None => found.push((owner.clone(), res, over, soft)),
        }
    };

    // Per owner.
    let tight = usage.mem_bytes as f64 > usage.budget.mem_bytes as f64 * SHARES_COUNT_ABOVE;
    for u in &usage.per_owner {
        let core = is_core(&u.owner);
        if (core || tight)
            && let Some(o) = over_mem(u.mem_bytes, u.share.mem_bytes)
        {
            add(&u.owner, Resource::Mem, o, false);
        }
        if let Some(o) = strike(cpu_strikes, &u.owner, over_cpu(u.cpu_cores, u.share.cpu_cores), sustain_samples) {
            add(&u.owner, Resource::Cpu, o, !core);
        }
    }

    // Core pool, combined (every pooled core owner's share is the whole pool).
    // A core owner whose share was raised beyond the pool (a daemon with
    // `mem=` / `cpu=` header limits) has its own budget, checked per owner
    // above, and stays out of the pool: it must not widen it for the others.
    let pool_mem = CORE_RESERVE_MEM.min(usage.budget.mem_bytes);
    let pool_cpu = CORE_RESERVE_CPU.min(usage.budget.cpu_cores);
    let core: Vec<&OwnerUsage> = usage
        .per_owner
        .iter()
        .filter(|u| is_core(&u.owner) && u.share.mem_bytes <= pool_mem && u.share.cpu_cores <= pool_cpu)
        .collect();
    let pool_key = core_pool_strike_key();
    if core.len() > 1 {
        let used_mem = core.iter().map(|u| u.mem_bytes).fold(0u64, u64::saturating_add);
        let used_cpu: f32 = core.iter().map(|u| u.cpu_cores).sum();
        if let Some(o) = over_mem(used_mem, pool_mem)
            && let Some(h) = heaviest(core.iter().copied(), Resource::Mem)
        {
            add(&h.owner, Resource::Mem, o, false);
        }
        if let Some(o) = strike(cpu_strikes, &pool_key, over_cpu(used_cpu, pool_cpu), sustain_samples)
            && let Some(h) = heaviest(core.iter().copied(), Resource::Cpu)
        {
            add(&h.owner, Resource::Cpu, o, false);
        }
    } else {
        cpu_strikes.remove(&pool_key);
    }

    // Whole tree.
    if let Some(o) = over_mem(usage.mem_bytes, usage.budget.mem_bytes)
        && let Some(h) = heaviest(usage.per_owner.iter(), Resource::Mem)
    {
        add(&h.owner, Resource::Mem, o, false);
    }
    let tree_key = tree_strike_key();
    if let Some(o) = strike(cpu_strikes, &tree_key, over_cpu(usage.cpu_cores, usage.budget.cpu_cores), sustain_samples)
        && let Some(h) = heaviest(usage.per_owner.iter(), Resource::Cpu)
    {
        add(&h.owner, Resource::Cpu, o, false);
    }

    // Forget counters of owners that are gone.
    cpu_strikes.retain(|k, _| *k == tree_key || *k == pool_key || usage.per_owner.iter().any(|u| &u.owner == k));

    let mut out: Vec<Violation> = found
        .into_iter()
        .filter_map(|(owner, resource, over, soft)| {
            let worst = worst_of(procs, &owner, resource)?;
            Some(Violation { owner, resource, over, worst, soft })
        })
        .collect();
    out.sort_by_key(|v| (v.owner.tag(), v.resource == Resource::Cpu));
    out
}

// ---------------------------------------------------------------------------
// Human-friendly sizes

/// Parse a size: `12G`, `12GiB`, `12 GB`, `1.5g`, `512M`, `64k`, `2T`, `4096`, `4096B`.
/// Units are binary (K = 1024). Returns `None` for garbage, negatives or overflow.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    if num.is_empty() {
        return None;
    }
    let unit = unit.trim().to_ascii_lowercase();
    let unit = unit.strip_suffix('b').unwrap_or(&unit);
    let unit = unit.strip_suffix('i').unwrap_or(unit);
    let mult: u64 = match unit {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    if num.contains('.') {
        let v: f64 = num.parse().ok()?;
        let b = v * mult as f64;
        (b.is_finite() && b >= 0.0 && b < u64::MAX as f64).then_some(b.round() as u64)
    } else {
        num.parse::<u64>().ok()?.checked_mul(mult)
    }
}

/// Inverse of [`parse_size`]: the largest unit that represents `b` exactly
/// (`12G`, `1536M`), else plain bytes.
pub fn format_size(b: u64) -> String {
    for (unit, shift) in [("T", 40), ("G", 30), ("M", 20), ("K", 10)] {
        let m = 1u64 << shift;
        if b >= m && b.is_multiple_of(m) {
            return format!("{}{unit}", b / m);
        }
    }
    b.to_string()
}

// ---------------------------------------------------------------------------
// config.toml

const KEYS_CPU: [&str; 2] = ["cpu", "cpu_cores"];
const KEYS_MEM: [&str; 2] = ["mem", "mem_bytes"];
const KEYS_HEADROOM: [&str; 2] = ["headroom", "headroom_bytes"];
const KEYS_GPU: [&str; 2] = ["gpu_mem", "gpu_mem_bytes"];
const KEYS_DISK: [&str; 2] = ["disk", "disk_bytes"];

fn size_value(key: &str, v: &toml::Value) -> anyhow::Result<u64> {
    match v {
        toml::Value::Integer(i) if *i >= 0 => Ok(*i as u64),
        toml::Value::Float(f) if *f >= 0.0 && f.is_finite() => Ok(f.round() as u64),
        toml::Value::String(s) => parse_size(s).ok_or_else(|| anyhow::anyhow!("[budget] {key} = {s:?}: not a size (try \"12G\")")),
        other => anyhow::bail!("[budget] {key}: expected a size like \"12G\", got {other}"),
    }
}

fn cpu_value(key: &str, v: &toml::Value) -> anyhow::Result<f32> {
    let c = match v {
        toml::Value::Integer(i) => *i as f32,
        toml::Value::Float(f) => *f as f32,
        toml::Value::String(s) => s.trim().parse::<f32>().map_err(|_| anyhow::anyhow!("[budget] {key} = {s:?}: not a number"))?,
        other => anyhow::bail!("[budget] {key}: expected a number of cores, got {other}"),
    };
    anyhow::ensure!(c.is_finite() && c > 0.0, "[budget] {key} must be > 0");
    Ok(c)
}

fn read_table(path: &Path) -> anyhow::Result<Option<toml::Table>> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(Some(
            toml::from_str::<toml::Table>(&s).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::anyhow!("{}: {e}", path.display())),
    }
}

/// Load overrides from `config.toml` (`[budget]` table; missing file = defaults).
pub fn load_overrides(path: &Path) -> anyhow::Result<BudgetOverrides> {
    let mut ov = BudgetOverrides::default();
    let Some(table) = read_table(path)? else { return Ok(ov) };
    let Some(budget) = table.get("budget") else { return Ok(ov) };
    let budget = budget.as_table().ok_or_else(|| anyhow::anyhow!("{}: `budget` must be a table", path.display()))?;
    for (k, v) in budget {
        let k = k.as_str();
        if KEYS_CPU.contains(&k) {
            ov.cpu_cores = Some(cpu_value(k, v)?);
        } else if KEYS_MEM.contains(&k) {
            ov.mem_bytes = Some(size_value(k, v)?);
        } else if KEYS_HEADROOM.contains(&k) {
            ov.headroom_bytes = Some(size_value(k, v)?);
        } else if KEYS_GPU.contains(&k) {
            ov.gpu_mem_bytes = Some(size_value(k, v)?);
        } else if KEYS_DISK.contains(&k) {
            ov.disk_bytes = Some(size_value(k, v)?);
        } else {
            tracing::warn!(path = %path.display(), key = k, "unknown key in [budget], ignored");
        }
    }
    Ok(ov)
}

/// Write `ov` as the `[budget]` table of `config.toml`, keeping every other
/// table untouched. All-`None` overrides remove the table. Atomic (tmp + rename).
pub fn save_overrides(path: &Path, ov: &BudgetOverrides) -> anyhow::Result<()> {
    let mut table = read_table(path)?.unwrap_or_default();
    let mut b = toml::Table::new();
    if let Some(c) = ov.cpu_cores {
        let v = if c.fract() == 0.0 && c.abs() < i64::MAX as f32 {
            toml::Value::Integer(c as i64)
        } else {
            toml::Value::Float(c as f64)
        };
        b.insert("cpu".into(), v);
    }
    for (key, val) in [
        ("mem", ov.mem_bytes),
        ("headroom", ov.headroom_bytes),
        ("gpu_mem", ov.gpu_mem_bytes),
        ("disk", ov.disk_bytes),
    ] {
        if let Some(v) = val {
            b.insert(key.into(), toml::Value::String(format_size(v)));
        }
    }
    if b.is_empty() {
        table.remove("budget");
    } else {
        table.insert("budget".into(), toml::Value::Table(b));
    }
    let text = toml::to_string(&table)?;
    write_atomic(path, text.as_bytes())
}

/// Write `bytes` to `path` through a sibling temp file + rename.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res.map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mlc_protocol::ids::AgentId;

    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;

    fn hw(cores: u32, mem: u64) -> Hardware {
        Hardware { cpu_model: "test".into(), cores, perf_cores: cores, efficiency_cores: 0, mem_bytes: mem }
    }

    fn budget(cpu: f32, mem: u64) -> Budget {
        Budget { cpu_cores: cpu, mem_bytes: mem, gpu_mem_bytes: DEFAULT_GPU_MEM, disk_bytes: None }
    }

    fn proc_(pid: u32, owner: ProcOwner, mem: u64, cpu: f32) -> ProcInfo {
        ProcInfo {
            key: ProcKey { pid, start_us: pid as u64 * 1000 },
            ppid: 1,
            pgid: pid,
            owner,
            argv: vec!["x".into()],
            signature: "x".into(),
            started_ms: 0,
            lifetime: LifetimeKind::Bounded,
            estimate: EstimateSource::Unknown,
            deadline_ms: None,
            mem_bytes: mem,
            cpu_cores: cpu,
            state: ProcState::Running,
            tracked_via: TrackedVia::Tag,
        }
    }

    fn refs(v: &[ProcInfo]) -> Vec<&ProcInfo> { v.iter().collect() }

    #[test]
    fn derive_defaults_and_overrides() {
        let b = derive(&hw(10, 16 * GIB), &BudgetOverrides::default());
        assert_eq!(b, Budget { cpu_cores: 10.0, mem_bytes: 12 * GIB, gpu_mem_bytes: 12 * GIB, disk_bytes: None });

        let b = derive(&hw(10, 16 * GIB), &BudgetOverrides { headroom_bytes: Some(2 * GIB), ..Default::default() });
        assert_eq!(b.mem_bytes, 14 * GIB);

        let ov = BudgetOverrides {
            cpu_cores: Some(4.5),
            mem_bytes: Some(8 * GIB),
            headroom_bytes: Some(GIB),
            gpu_mem_bytes: Some(6 * GIB),
            disk_bytes: Some(100 * GIB),
        };
        let b = derive(&hw(10, 16 * GIB), &ov);
        assert_eq!(b, Budget { cpu_cores: 4.5, mem_bytes: 8 * GIB, gpu_mem_bytes: 6 * GIB, disk_bytes: Some(100 * GIB) });

        // Tiny machine: never a zero budget.
        let b = derive(&hw(0, 2 * GIB), &BudgetOverrides::default());
        assert_eq!(b.mem_bytes, GIB);
        assert_eq!(b.cpu_cores, 1.0);
        // Nonsense overrides fall back to the hardware.
        let b = derive(&hw(8, 16 * GIB), &BudgetOverrides { cpu_cores: Some(-1.0), mem_bytes: Some(0), ..Default::default() });
        assert_eq!((b.cpu_cores, b.mem_bytes), (8.0, 12 * GIB));
    }

    #[test]
    fn split_core_pool_and_agents() {
        let b = budget(10.0, 12 * GIB);
        let a1 = ProcOwner::Agent(AgentId::new());
        let a2 = ProcOwner::Agent(AgentId::new());
        let mcp = ProcOwner::Other("mcp".into());
        let owners = vec![ProcOwner::Daemon("mlcd".into()), ProcOwner::Ui, ProcOwner::Cli, a1.clone(), a2.clone(), mcp.clone()];
        let s = split(&b, &owners);
        assert_eq!(s.len(), 6);
        for core in [ProcOwner::Daemon("mlcd".into()), ProcOwner::Ui, ProcOwner::Cli] {
            assert_eq!(s[&core].mem_bytes, CORE_RESERVE_MEM);
            assert_eq!(s[&core].cpu_cores, CORE_RESERVE_CPU);
        }
        let rest = 12 * GIB - CORE_RESERVE_MEM;
        for a in [&a1, &a2, &mcp] {
            assert_eq!(s[a].mem_bytes, rest / 3);
            assert!((s[a].cpu_cores - 3.0).abs() < 1e-6);
            assert_eq!(s[a].gpu_mem_bytes, 4 * GIB);
        }
        // Duplicates do not shrink shares.
        let s2 = split(&b, &[a1.clone(), a1.clone()]);
        assert_eq!(s2[&a1].mem_bytes, rest);
        // Empty input.
        assert!(split(&b, &[]).is_empty());
    }

    #[test]
    fn split_floor() {
        let b = budget(2.0, 2 * GIB);
        let owners: Vec<ProcOwner> = (0..20).map(|_| ProcOwner::Agent(AgentId::new())).collect();
        let s = split(&b, &owners);
        for o in &owners {
            assert_eq!(s[o].mem_bytes, MIN_SHARE_MEM);
            assert_eq!(s[o].cpu_cores, MIN_SHARE_CPU);
        }
        // Budget smaller than the reserve: the reserve is clamped.
        let small = budget(0.5, GIB);
        let s = split(&small, &[ProcOwner::Ui]);
        assert_eq!(s[&ProcOwner::Ui].mem_bytes, GIB);
        assert_eq!(s[&ProcOwner::Ui].cpu_cores, 0.5);
    }

    #[test]
    fn usage_aggregates_live_only() {
        let a = ProcOwner::Agent(AgentId::new());
        let mut dead = proc_(4, a.clone(), 10 * GIB, 8.0);
        dead.state = ProcState::Exited { code: Some(0), signal: None };
        let procs = vec![
            proc_(1, ProcOwner::Daemon("mlcd".into()), 300 * MIB, 0.2),
            proc_(2, a.clone(), GIB, 1.0),
            proc_(3, a.clone(), GIB, 0.5),
            dead,
            proc_(5, ProcOwner::Ui, 200 * MIB, f32::NAN),
        ];
        let b = budget(8.0, 12 * GIB);
        let u = usage(&hw(8, 16 * GIB), &b, &refs(&procs));
        assert_eq!(u.per_owner.len(), 3);
        // Core owners first.
        assert!(is_core(&u.per_owner[0].owner) && is_core(&u.per_owner[1].owner));
        let ua = u.per_owner.iter().find(|x| x.owner == a).unwrap();
        assert_eq!((ua.mem_bytes, ua.procs), (2 * GIB, 2));
        assert!((ua.cpu_cores - 1.5).abs() < 1e-6);
        assert_eq!(ua.share.mem_bytes, 12 * GIB - CORE_RESERVE_MEM);
        assert_eq!(u.mem_bytes, 2 * GIB + 500 * MIB);
        assert!((u.cpu_cores - 1.7).abs() < 1e-5);
        assert_eq!(u.budget, b);
    }

    #[test]
    fn mem_violation_is_immediate_and_targets_heaviest() {
        let a = ProcOwner::Agent(AgentId::new());
        let b = budget(8.0, 4 * GIB + CORE_RESERVE_MEM);
        let procs = vec![proc_(10, a.clone(), 3 * GIB, 0.1), proc_(11, a.clone(), 2 * GIB, 0.9)];
        let u = usage(&hw(8, 16 * GIB), &b, &refs(&procs));
        let mut strikes = HashMap::new();
        let v = violations(&u, &refs(&procs), &mut strikes, 10);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].owner, a);
        assert_eq!(v[0].resource, Resource::Mem);
        assert_eq!(v[0].worst.pid, 10);
        assert!((v[0].over - 0.25).abs() < 1e-4, "{}", v[0].over);
    }

    #[test]
    fn cpu_violation_needs_sustain_and_resets() {
        let a = ProcOwner::Agent(AgentId::new());
        let b = budget(5.0, 16 * GIB); // agent share: 4 cores
        let hot = vec![proc_(1, a.clone(), MIB, 3.0), proc_(2, a.clone(), MIB, 3.0)];
        let cool = vec![proc_(1, a.clone(), MIB, 1.0), proc_(2, a.clone(), MIB, 1.0)];
        let h = hw(5, 32 * GIB);
        let mut strikes = HashMap::new();
        let run = |procs: &Vec<ProcInfo>, strikes: &mut HashMap<ProcOwner, u32>| {
            let u = usage(&h, &b, &refs(procs));
            violations(&u, &refs(procs), strikes, 3)
        };
        assert!(run(&hot, &mut strikes).is_empty());
        assert!(run(&hot, &mut strikes).is_empty());
        assert!(run(&cool, &mut strikes).is_empty()); // reset
        assert!(!strikes.contains_key(&a));
        assert!(run(&hot, &mut strikes).is_empty());
        assert!(run(&hot, &mut strikes).is_empty());
        let v = run(&hot, &mut strikes);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].resource, Resource::Cpu);
        assert!((v[0].over - 0.5).abs() < 1e-4);
        assert!(!v[0].soft, "six cores are more than the whole tree may use");
        assert_eq!(v[0].worst.pid, 1); // tie → lowest key
        // Keeps firing while over.
        assert_eq!(run(&hot, &mut strikes).len(), 1);
        // Owner gone → counter dropped.
        assert!(run(&vec![], &mut strikes).is_empty());
        assert!(!strikes.contains_key(&a));
    }

    #[test]
    fn sustain_zero_or_one_is_immediate() {
        let a = ProcOwner::Agent(AgentId::new());
        let b = budget(2.0, 16 * GIB);
        let procs = vec![proc_(1, a.clone(), MIB, 1.5)];
        let u = usage(&hw(2, 32 * GIB), &b, &refs(&procs));
        assert_eq!(violations(&u, &refs(&procs), &mut HashMap::new(), 0).len(), 1);
        assert_eq!(violations(&u, &refs(&procs), &mut HashMap::new(), 1).len(), 1);
    }

    #[test]
    fn whole_tree_over_total_goes_to_heaviest_owner() {
        // 30 agents at the floor share exceed a small total without any of them being over its share.
        let b = budget(64.0, 4 * GIB);
        let owners: Vec<ProcOwner> = (0..30).map(|_| ProcOwner::Agent(AgentId::new())).collect();
        let mut procs: Vec<ProcInfo> =
            owners.iter().enumerate().map(|(i, o)| proc_(100 + i as u32, o.clone(), 200 * MIB, 0.1)).collect();
        procs[7].mem_bytes = 250 * MIB;
        let u = usage(&hw(64, 64 * GIB), &b, &refs(&procs));
        assert!(u.per_owner.iter().all(|o| o.mem_bytes <= o.share.mem_bytes));
        let v = violations(&u, &refs(&procs), &mut HashMap::new(), 10);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].owner, owners[7]);
        assert_eq!(v[0].resource, Resource::Mem);
        assert_eq!(v[0].worst.pid, 107);
    }

    #[test]
    fn core_pool_combined() {
        let b = budget(8.0, 12 * GIB);
        let procs = vec![
            proc_(1, ProcOwner::Daemon("mlcd".into()), GIB, 0.1),
            proc_(2, ProcOwner::Ui, 900 * MIB, 0.1),
            proc_(3, ProcOwner::Ui, 10 * MIB, 0.1),
        ];
        let u = usage(&hw(8, 16 * GIB), &b, &refs(&procs));
        let v = violations(&u, &refs(&procs), &mut HashMap::new(), 10);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].owner, ProcOwner::Daemon("mlcd".into()));
        assert_eq!(v[0].worst.pid, 1);
        // A single core owner under the pool is fine.
        let one = &procs[..1];
        let u = usage(&hw(8, 16 * GIB), &b, &refs(one));
        assert!(violations(&u, &refs(one), &mut HashMap::new(), 10).is_empty());
    }

    #[test]
    fn self_budgeted_daemon_leaves_core_pool() {
        // mlcd with `# mlc: mem=4G` (supervisor applies header limits to shares).
        let b = budget(8.0, 12 * GIB);
        let procs = vec![
            proc_(1, ProcOwner::Daemon("mlcd".into()), 3 * GIB, 0.1),
            proc_(2, ProcOwner::Ui, 900 * MIB, 0.1),
        ];
        let mut u = usage(&hw(8, 16 * GIB), &b, &refs(&procs));
        for ou in &mut u.per_owner {
            if ou.owner == ProcOwner::Daemon("mlcd".into()) {
                ou.share.mem_bytes = 4 * GIB;
            }
        }
        assert!(violations(&u, &refs(&procs), &mut HashMap::new(), 10).is_empty());
        // Over its own limit it is still enforced.
        let procs = vec![proc_(1, ProcOwner::Daemon("mlcd".into()), 5 * GIB, 0.1)];
        let mut u = usage(&hw(8, 16 * GIB), &b, &refs(&procs));
        u.per_owner[0].share.mem_bytes = 4 * GIB;
        let v = violations(&u, &refs(&procs), &mut HashMap::new(), 10);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].owner, ProcOwner::Daemon("mlcd".into()));
    }

    #[test]
    fn duplicate_checks_keep_max_over() {
        let a = ProcOwner::Agent(AgentId::new());
        // Agent over its share and the tree over total: one violation, larger over.
        let b = budget(8.0, CORE_RESERVE_MEM + GIB);
        let procs = vec![proc_(1, a.clone(), 3 * GIB, 0.0)];
        let u = usage(&hw(8, 16 * GIB), &b, &refs(&procs));
        let v = violations(&u, &refs(&procs), &mut HashMap::new(), 10);
        assert_eq!(v.len(), 1);
        assert!((v[0].over - 2.0).abs() < 1e-4, "{}", v[0].over);
    }

    /// Forty agents, 400 MB each, on a Mac with 32 GB; the first builds with 1.5 GB more and four cores.
    fn swarm_with_a_build() -> (Vec<ProcOwner>, Vec<ProcInfo>) {
        let owners: Vec<ProcOwner> = (0..40).map(|_| ProcOwner::Agent(AgentId::new())).collect();
        let mut procs: Vec<ProcInfo> = owners.iter().enumerate().map(|(i, o)| proc_(100 + i as u32, o.clone(), 400 * MIB, 0.05)).collect();
        procs.push(proc_(500, owners[0].clone(), 1536 * MIB, 4.0));
        (owners, procs)
    }

    #[test]
    fn a_build_in_a_big_swarm_is_left_alone_while_the_mac_has_room() {
        let (h, b) = (hw(10, 32 * GIB), budget(10.0, 28 * GIB));
        let (owners, procs) = swarm_with_a_build();
        let u = usage(&h, &b, &refs(&procs));
        let me = u.per_owner.iter().find(|x| x.owner == owners[0]).unwrap();
        assert!(me.mem_bytes > me.share.mem_bytes && me.cpu_cores > me.share.cpu_cores, "over both shares");
        let mut strikes = HashMap::new();
        for _ in 0..50 {
            let v = violations(&u, &refs(&procs), &mut strikes, 10);
            assert!(v.iter().all(|v| v.soft && v.resource == Resource::Cpu && v.worst.pid == 500), "{v:?}");
        }
    }

    #[test]
    fn shares_count_again_when_the_tree_is_nearly_full() {
        let (owners, procs) = swarm_with_a_build();
        let used: u64 = procs.iter().map(|p| p.mem_bytes).sum();
        let of = |fill: f64| {
            let b = budget(10.0, (used as f64 / fill) as u64);
            let mut u = usage(&hw(10, 32 * GIB), &b, &refs(&procs));
            // The others are within theirs, whatever the budget.
            u.per_owner.iter_mut().filter(|x| x.owner != owners[0]).for_each(|x| x.share.mem_bytes = GIB);
            violations(&u, &refs(&procs), &mut HashMap::new(), 100)
        };
        assert!(of(0.80).is_empty());
        let v = of(0.90);
        assert_eq!(v.iter().map(|v| (v.owner.clone(), v.resource, v.worst.pid, v.soft)).collect::<Vec<_>>(), vec![(owners[0].clone(), Resource::Mem, 500, false)]);
        // Full: the heaviest, share or not.
        let v = of(1.10);
        assert_eq!(v.iter().map(|v| (v.worst.pid, v.soft)).collect::<Vec<_>>(), vec![(500, false)]);
    }

    #[test]
    fn the_whole_tree_and_core_owners_are_never_soft() {
        let a = ProcOwner::Agent(AgentId::new());
        let b = budget(4.0, 16 * GIB);
        // The agent is over its share and the tree over all cores: the second counts.
        let procs = vec![proc_(1, a, MIB, 5.0)];
        let v = violations(&usage(&hw(4, 32 * GIB), &b, &refs(&procs)), &refs(&procs), &mut HashMap::new(), 1);
        assert_eq!(v.iter().map(|v| (v.resource, v.soft)).collect::<Vec<_>>(), vec![(Resource::Cpu, false)]);
        let procs = vec![proc_(2, ProcOwner::Daemon("mlcd".into()), 2 * GIB, 2.0)];
        let v = violations(&usage(&hw(4, 32 * GIB), &b, &refs(&procs)), &refs(&procs), &mut HashMap::new(), 1);
        assert_eq!(v.iter().map(|v| (v.resource, v.soft)).collect::<Vec<_>>(), vec![(Resource::Mem, false), (Resource::Cpu, false)]);
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("12G"), Some(12 * GIB));
        assert_eq!(parse_size("12GiB"), Some(12 * GIB));
        assert_eq!(parse_size("12 gb"), Some(12 * GIB));
        assert_eq!(parse_size("1.5G"), Some(1536 * MIB));
        assert_eq!(parse_size("512M"), Some(512 * MIB));
        assert_eq!(parse_size("64k"), Some(64 << 10));
        assert_eq!(parse_size("2T"), Some(2 << 40));
        assert_eq!(parse_size("4096"), Some(4096));
        assert_eq!(parse_size("4096B"), Some(4096));
        for bad in ["", "G", "-1G", "12X", "1.2.3G", "99999999999T"] {
            assert_eq!(parse_size(bad), None, "{bad}");
        }
        assert_eq!(format_size(12 * GIB), "12G");
        assert_eq!(format_size(1536 * MIB), "1536M");
        assert_eq!(format_size(2 << 40), "2T");
        assert_eq!(format_size(1000), "1000");
        assert_eq!(format_size(0), "0");
        for v in [0, 1, 1023, 4096, 1536 * MIB, 12 * GIB, 3 << 40, 123_456_789] {
            assert_eq!(parse_size(&format_size(v)), Some(v));
        }
    }

    #[test]
    fn overrides_roundtrip_and_preserve_other_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("subzero").join("config.toml");
        // Missing file = defaults.
        assert_eq!(load_overrides(&path).unwrap(), BudgetOverrides::default());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[other]\nkeep = true\n\n[budget]\nmem = \"12G\"\ncpu = 6\nwhatever = 1\n").unwrap();
        let ov = load_overrides(&path).unwrap();
        assert_eq!(ov, BudgetOverrides { mem_bytes: Some(12 * GIB), cpu_cores: Some(6.0), ..Default::default() });

        let ov = BudgetOverrides {
            cpu_cores: Some(2.5),
            mem_bytes: Some(1536 * MIB),
            headroom_bytes: Some(3 * GIB),
            gpu_mem_bytes: Some(8 * GIB),
            disk_bytes: Some(1000),
        };
        save_overrides(&path, &ov).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("mem = \"1536M\""), "{text}");
        assert!(text.contains("keep = true"), "{text}");
        assert_eq!(load_overrides(&path).unwrap(), ov);
        // No stray temp files.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1, "{names:?}");

        // Integer cores are written as integers; all-None removes the table.
        save_overrides(&path, &BudgetOverrides { cpu_cores: Some(4.0), ..Default::default() }).unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("cpu = 4\n"));
        save_overrides(&path, &BudgetOverrides::default()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("budget") && text.contains("keep = true"), "{text}");
        assert_eq!(load_overrides(&path).unwrap(), BudgetOverrides::default());
    }

    #[test]
    fn overrides_aliases_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[budget]\ncpu_cores = 3.5\nmem_bytes = 1073741824\ngpu_mem_bytes = \"4GiB\"\n").unwrap();
        let ov = load_overrides(&path).unwrap();
        assert_eq!(ov.cpu_cores, Some(3.5));
        assert_eq!(ov.mem_bytes, Some(GIB));
        assert_eq!(ov.gpu_mem_bytes, Some(4 * GIB));

        std::fs::write(&path, "[budget]\nmem = \"lots\"\n").unwrap();
        assert!(load_overrides(&path).is_err());
        std::fs::write(&path, "[budget]\ncpu = 0\n").unwrap();
        assert!(load_overrides(&path).is_err());
        std::fs::write(&path, "budget = 3\n").unwrap();
        assert!(load_overrides(&path).is_err());
        std::fs::write(&path, "not toml [").unwrap();
        assert!(load_overrides(&path).is_err());
        // A broken file is never clobbered by save.
        assert!(save_overrides(&path, &BudgetOverrides::default()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not toml [");
    }
}
