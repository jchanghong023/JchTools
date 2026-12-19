use super::realtest::permission;

#[test]
fn cannot_reuse_a_grant_for_another_write_or_a_batch() {
    let git = ["realtest::git", "--nocapture"];
    assert!(permission("git", Some("git"), None, git.into_iter()).is_ok());
    assert!(permission("p2p", Some("git"), None, ["realtest::p2p"].into_iter()).is_err());
    for args in [
        &["realtest::"][..],
        &["realtest::git", "realtest::red"],
        &[],
    ] {
        assert!(permission("git", Some("git"), None, args.iter()).is_err());
    }
}

#[test]
fn sharing_requires_its_own_model_grant() {
    for grant in [None, Some("model")] {
        assert!(permission(
            "sharing",
            Some("sharing"),
            grant,
            ["realtest::sharing"].into_iter()
        )
        .is_err());
    }
}
