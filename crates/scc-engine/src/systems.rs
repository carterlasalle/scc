//! Engine multi-repo stitching (values; CLI renders).

// trace:v1 id=impl.scc-engine-systems.stitch-contained work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn stitch(
    root: &std::path::Path,
    members: &[std::path::PathBuf],
) -> crate::Result<(Vec<scc_store::system::Member>, Vec<scc_store::system::Stitch>)> {
    let resolved: Vec<std::path::PathBuf> = members
        .iter()
        .map(|p| crate::workspace::contained_path(root, p))
        .collect::<crate::Result<Vec<_>>>()?;
    let roots: Vec<&std::path::Path> = resolved.iter().map(|p| p.as_path()).collect();
    let sys = scc_store::system::System::open(&roots)?;
    let mut all = sys.stitch_routes()?;
    all.extend(sys.stitch_topics()?);
    all.extend(sys.stitch_package_exports()?);
    Ok((sys.members, all))
}
