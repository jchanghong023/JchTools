use super::*;
use crate::git_tools::merge::{fetch_and_merge, MergeAttempts, MergeOutcome};

#[test]
fn restart_refuses_a_retargeted_origin_or_another_local_branch() {
    let dir = temp_repo();
    let root = dir.path();
    for changed_branch in [false, true] {
        let mut entries = startup_script(root, "", any_ok("0\t1\n"));
        let mut probe = push_probe("a1");
        if changed_branch {
            entries[1] = any_ok("refs/heads/topic\n");
            entries[11] = any_ok("upstream\n");
            probe[0] = any_ok("refs/heads/topic\n");
            probe[1] = any_ok("origin\n");
            probe[2] = any_ok("refs/heads/main\n");
            probe[9] = any_ok("upstream\n");
        } else {
            for slot in [&mut entries[9..11], &mut probe[7..9]] {
                for reply in slot {
                    *reply = any_ok("https://other.example/repo.git\n");
                }
            }
        }
        entries.push(any_ok("a1\n"));
        entries.extend(probe);
        entries.push(any_ok("=\trefs/heads/main:refs/heads/main\t[up to date]\n"));
        let git = FakeGit::new(entries);
        pending("a1").save(&git, root).unwrap();
        let shared = Arc::new(GitShared::new());
        let text = run_with(&git, root, &Control::default(), &|_| {}, &shared);
        assert!(text.contains(if changed_branch { "分支" } else { "地址" }), "{text}");
        assert!(!git.calls().iter().any(|call| call[0] == "push"));
        assert_eq!(Pending::load(&git, root).unwrap().unwrap().head, "a1");
    }
}

const FIXED: &str = ":100644 100644 aaa bbb M\0other.txt\0";

#[test]
fn external_resolution_only_accepts_the_expected_merge_and_fixed_paths() {
    let gitlink = ":160000 160000 aaa ccc M\0vendor\0";
    let extra = format!("{FIXED}{gitlink}");
    for (parents, diff, staged, allowed) in [
        ("c3 a1 b2", FIXED, "", true),
        ("c3 a1 b4", FIXED, "", false),
        ("c3 a1 b2", ":100644 100644 aaa ccc M\0other.txt\0", "", false),
        ("c3 a1 b2", extra.as_str(), "", false),
        ("c3 a1 b2", FIXED, gitlink, false),
    ] {
        let dir = temp_repo();
        let root = dir.path();
        let mut entries = startup_script(root, "", any_ok("0\t2\n"));
        entries.extend([any_ok("c3"), any_ok(parents), any_ok(diff), any_ok(staged), pushed("c3")]);
        let git = FakeGit::new(entries);
        let mut record = pending("a1");
        record.conflict = Some(crate::git_tools::recovery::Conflict {
            incoming: "b2".into(), generation: Some("123".into()),
            paths: vec!["file.txt".into()], staged: FIXED.into(),
        });
        record.save(&git, root).unwrap();
        let shared = Arc::new(GitShared::new());
        let text = run_with(&git, root, &Control::default(), &|_| {}, &shared);
        assert_eq!(text.contains("全部完成"), allowed, "{text}");
        assert_eq!(git.calls().iter().any(|call| call[0] == "push"), allowed);
        assert_eq!(Pending::load(&git, root).unwrap().is_none(), allowed);
    }
}

#[test]
fn autostash_conflict_without_merge_head_resumes_the_finished_merge() {
    let dir = temp_repo();
    let root = dir.path();
    let mut entries = vec![any_ok(""), any_ok(""), any_ok("file.txt\0"),
        any_ok("b2"), any_ok("c3 a1 b2"), any_ok("")];
    entries.extend(startup_script(root, "", any_ok("0\t2\n")));
    entries.extend([any_ok("c3"), any_ok(""), pushed("c3")]);
    let git = FakeGit::new(entries);
    pending("a1").save(&git, root).unwrap();
    let shared = Arc::new(GitShared::new());
    let control = Control::default();
    let ctx = make_ctx(&control, &shared, &|_| {});
    assert!(matches!(fetch_and_merge(&git, root, "origin", "main", &ctx, &mut true,
        &MergeAttempts::default()), MergeOutcome::Conflict(_)));
    assert_eq!(Pending::load(&git, root).unwrap().unwrap().head, "c3");
    let text = run_with(&git, root, &control, &|_| {}, &shared);
    assert!(text.contains("全部完成"), "{text}");
    assert!(!git.calls().iter().any(|call| call[0] == "commit"));
    git.assert_exhausted();
}
