use devmap_analyze::model::CommunityReport;
use devmap_resolve::Resolver;
use devmap_store::Store;

#[test]
fn targeted_communities_read_succeeds_without_touching_analysis_disclosure() {
    let store = Store::open_in_memory().expect("open in-memory store");
    assert!(store
        .latest_communities()
        .expect("empty store communities")
        .is_none());

    let resolution = Resolver::new()
        .resolve_all(&[])
        .expect("resolve empty extractions");
    let mut analysis = devmap_analyze::analyze(&[], &resolution);
    analysis.communities.push(CommunityReport {
        community_id: 1,
        name: "api-cluster".to_string(),
        members: vec!["src/api/routes.ts::handle".to_string()],
        cohesion_score: 0.9,
        dominant_area: Some("src/api".to_string()),
        member_centrality: Vec::new(),
        package_root: None,
        package_id: None,
        ecosystem: None,
        sub_clusters: Vec::new(),
    });
    let gen = store
        .save_generation(&[], &resolution, &analysis)
        .expect("save generation");

    // Targeted $.communities read returns the persisted communities.
    let loaded = store
        .communities_in_generation(gen)
        .expect("communities_in_generation")
        .expect("generation exists");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].name, "api-cluster");
    assert_eq!(loaded[0].members, vec!["src/api/routes.ts::handle"]);

    let (latest_gen, latest) = store
        .latest_communities()
        .expect("latest_communities")
        .expect("latest exists");
    assert_eq!(latest_gen, gen);
    assert_eq!(latest.len(), 1);

    // Non-existent generation returns Ok(None).
    assert!(store
        .communities_in_generation(gen + 99)
        .expect("missing gen")
        .is_none());
}
