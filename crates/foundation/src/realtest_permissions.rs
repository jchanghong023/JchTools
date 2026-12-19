use super::realtest::permission;

#[test]
fn cannot_reuse_a_grant_for_another_write_or_a_batch() {
    let git = [
        "git_tools::realtest::git",
        "--exact",
        "--nocapture",
        "--test-threads=1",
    ];
    assert!(permission("git", Some("git"), None, git.into_iter()).is_ok());
    let p2p = [
        "transport::realtest::p2p",
        "--exact",
        "--nocapture",
        "--test-threads=1",
    ];
    assert!(permission("p2p", Some("git"), None, p2p.into_iter()).is_err());
    for args in [
        &["realtest::"][..],
        &["realtest::git", "realtest::red"],
        &["realtest::git", "--nocapture", "--test-threads=1"],
        &[],
    ] {
        assert!(permission("git", Some("git"), None, args.iter()).is_err());
    }
}

#[test]
fn sharing_requires_its_own_model_grant() {
    let args = [
        "sharing::gateway::realtest::sharing",
        "--exact",
        "--nocapture",
        "--test-threads=1",
    ];
    for grant in [None, Some("model")] {
        assert!(permission("sharing", Some("sharing"), grant, args.into_iter()).is_err());
    }
    assert!(permission(
        "sharing",
        Some("sharing"),
        Some("sharing"),
        args.into_iter()
    )
    .is_ok());
}
