//! Engine multi-repo stitching (values; CLI renders).

/// Stitch explicitly supplied, already-indexed member checkout roots.
/// The CLI `scc system --member <path>` passes operator-selected checkouts
/// here, including siblings outside the current repository root.
// trace:v1 id=impl.scc-engine-systems.stitch work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn stitch(
    members: &[std::path::PathBuf],
) -> crate::Result<(Vec<scc_store::system::Member>, Vec<scc_store::system::Stitch>)> {
    let roots: Vec<&std::path::Path> = members.iter().map(|p| p.as_path()).collect();
    stitch_roots(&roots)
}

/// Root-aware variant for untrusted/engine-operation callers: every member
/// path must resolve inside `root` (canonical containment).
// trace:v1 id=impl.scc-engine-systems.stitch-contained work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn stitch_contained(
    root: &std::path::Path,
    members: &[std::path::PathBuf],
) -> crate::Result<(Vec<scc_store::system::Member>, Vec<scc_store::system::Stitch>)> {
    let resolved: Vec<std::path::PathBuf> = members
        .iter()
        .map(|p| crate::workspace::contained_path(root, p))
        .collect::<crate::Result<Vec<_>>>()?;
    let roots: Vec<&std::path::Path> = resolved.iter().map(|p| p.as_path()).collect();
    stitch_roots(&roots)
}

// trace:exempt reason=internal-detail
fn stitch_roots(
    roots: &[&std::path::Path],
) -> crate::Result<(Vec<scc_store::system::Member>, Vec<scc_store::system::Stitch>)> {
    let sys = scc_store::system::System::open(roots)?;
    let mut all = sys.stitch_routes()?;
    all.extend(sys.stitch_topics()?);
    all.extend(sys.stitch_package_exports()?);
    Ok((sys.members, all))
}
