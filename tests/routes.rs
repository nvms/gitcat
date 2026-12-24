mod common;

use std::path::Path;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use gitcat::{Config, git, web};
use http_body_util::BodyExt;
use tower::ServiceExt;

async fn get(root: &Path, uri: &str) -> (StatusCode, String) {
    let config = Arc::new(Config::new(root, "test".to_owned()).expect("config"));
    let response = web::router(config)
        .oneshot(
            Request::builder()
                .uri(uri)
                .header("host", "git.example.com")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");

    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();

    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Syntax highlighting wraps tokens in spans, so assertions about what a page
/// says have to look at the text, not the markup.
fn text_of(html: &str) -> String {
    let mut out = String::new();
    let mut inside_tag = false;

    for c in html.chars() {
        match c {
            '<' => inside_tag = true,
            '>' => inside_tag = false,
            _ if !inside_tag => out.push(c),
            _ => {}
        }
    }

    out
}

struct Fixture {
    root_commit: String,
    head: String,
}

/// A repository with two commits: the second edits a file, adds one, and
/// deletes another, so a single diff exercises every change status.
fn fixture(root: &Path) -> Fixture {
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("keep.txt"), "one\ntwo\nthree\n").expect("write");
    std::fs::write(work.join("gone.txt"), "delete me\n").expect("write");
    std::fs::create_dir(work.join("src")).expect("mkdir");
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial commit", 1_700_000_000);
    let root_commit = common::capture(&work, &["rev-parse", "HEAD"]);

    std::fs::write(work.join("keep.txt"), "one\nTWO\nthree\n").expect("write");
    std::fs::remove_file(work.join("gone.txt")).expect("remove");
    std::fs::write(work.join("added.txt"), "brand new\n").expect("write");
    common::git(&work, &["add", "-A"]);
    common::commit(&work, "second commit", 1_700_000_100);
    let head = common::capture(&work, &["rev-parse", "HEAD"]);

    common::git(&work, &["tag", "v1.0.0"]);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    Fixture { root_commit, head }
}

#[tokio::test]
async fn summary_shows_clone_url_commits_and_refs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());

    let (status, body) = get(tmp.path(), "/demo").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("git clone http://"));
    assert!(body.contains("demo.git"));
    assert!(body.contains("second commit"));
    assert!(body.contains("initial commit"));
    assert!(body.contains("v1.0.0"));
    assert!(body.contains("main"));
}

#[tokio::test]
async fn log_lists_history() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());

    let (status, body) = get(tmp.path(), "/demo/log/main").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("second commit"));
    assert!(body.contains("initial commit"));
}

#[tokio::test]
async fn commit_diff_reports_every_change_status() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fixture = fixture(tmp.path());

    let (status, body) = get(tmp.path(), &format!("/demo/commit/{}", fixture.head)).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("second commit"));
    assert!(body.contains("modified"));
    assert!(body.contains("added"));
    assert!(body.contains("deleted"));
    assert!(body.contains("keep.txt"));
    assert!(body.contains("+TWO"));
    assert!(body.contains("-two"));
}

#[tokio::test]
async fn root_commit_diffs_against_the_empty_tree() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fixture = fixture(tmp.path());

    let (status, body) = get(tmp.path(), &format!("/demo/commit/{}", fixture.root_commit)).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("initial commit"));
    assert!(body.contains("added"));
    assert!(!body.contains("deleted"));
    assert!(body.contains("+one"));
}

#[tokio::test]
async fn tree_lists_directories_before_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());

    let (status, body) = get(tmp.path(), "/demo/tree/main").await;

    assert_eq!(status, StatusCode::OK);

    let src = body.find("src/").expect("directory entry");
    let keep = body.find("keep.txt").expect("file entry");
    assert!(src < keep, "directories should sort first");
}

#[tokio::test]
async fn tree_navigates_into_a_subdirectory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());

    let (status, body) = get(tmp.path(), "/demo/tree/main/src").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("main.rs"));
    assert!(body.contains(".."));
}

#[tokio::test]
async fn blob_shows_file_contents_and_raw_serves_bytes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());

    let (status, body) = get(tmp.path(), "/demo/blob/main/src/main.rs").await;
    assert_eq!(status, StatusCode::OK);
    assert!(text_of(&body).contains("fn main() {}"));
    assert!(body.contains("syn-"), "source should be highlighted");

    let (status, raw) = get(tmp.path(), "/demo/raw/main/src/main.rs").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(raw, "fn main() {}\n");
}

#[tokio::test]
async fn unknown_revisions_and_paths_are_404() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());

    for uri in [
        "/demo/tree/nope",
        "/demo/blob/main/does-not-exist.txt",
        "/demo/log/nope",
        "/demo/commit/0000000000000000000000000000000000000000",
        "/missing",
        "/demo/tree/main/keep.txt",
    ] {
        let (status, _) = get(tmp.path(), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri} should 404");
    }
}

#[tokio::test]
async fn a_traversal_attempt_in_the_repo_name_is_404() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());
    std::fs::write(tmp.path().join("secret"), "top secret").expect("write");

    for uri in ["/..%2Fsecret", "/.%2E/secret", "/demo%2F..%2Fsecret"] {
        let (status, _) = get(tmp.path(), uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri} should 404");
    }
}

#[tokio::test]
async fn raw_output_cannot_be_sniffed_as_html() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("evil.html"), "<script>alert(1)</script>").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "add page", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let config = Arc::new(Config::new(root, "test".to_owned()).expect("config"));
    let response = web::router(config)
        .oneshot(
            Request::builder()
                .uri("/demo/raw/main/evil.html")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");

    assert_eq!(
        response.headers()["content-type"],
        "text/plain; charset=utf-8"
    );
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn blob_view_escapes_file_contents() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("evil.html"), "<script>alert(1)</script>").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "add page", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (_, body) = get(root, "/demo/blob/main/evil.html").await;

    assert!(
        !body.contains("<script"),
        "no live script tag may be emitted"
    );
    assert!(!body.contains("alert(1)</script>"));
    assert!(body.contains("&lt;"), "markup must arrive escaped");
    assert!(text_of(&body).contains("alert(1)"), "as visible text");
}

#[tokio::test]
async fn summary_renders_the_readme_and_lists_the_tree_first() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(
        work.join("README.md"),
        "# Demo\n\nSome *docs*.\n\n```rust\nfn main() {}\n```\n",
    )
    .expect("write");
    std::fs::write(work.join("code.rs"), "fn main() {}\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (status, body) = get(root, "/demo").await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<h1 id="demo">Demo</h1>"#),
        "readme is rendered markdown"
    );
    assert!(body.contains("<em>docs</em>"));
    assert!(body.contains("syn-"), "readme code block is highlighted");

    let tree = body.find("code.rs").expect("tree entry");
    let commits = body.find("recent commits").expect("commits section");
    let refs = body.find(">refs<").expect("refs section");
    let readme = body.find(r#"<h1 id="demo">Demo</h1>"#).expect("readme");

    assert!(tree < commits, "files panel comes first");
    assert!(commits < refs, "commits panel comes before refs");
    assert!(
        refs < readme,
        "the readme is last, so nothing below it reads as part of it"
    );
    assert!(
        !body.contains("<h2>README.md</h2>"),
        "the readme needs no heading of its own"
    );
}

#[tokio::test]
async fn any_markdown_blob_renders_as_markdown() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");
    std::fs::create_dir(work.join("docs")).expect("mkdir");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(
        work.join("docs/guide.md"),
        "## Guide\n\n[next](./other.md)\n\n![img](pic.png)\n",
    )
    .expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (status, body) = get(root, "/demo/blob/main/docs/guide.md").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains(r#"<h2 id="guide">Guide</h2>"#));
    assert!(
        body.contains(r#"href="/demo/blob/main/docs/other.md""#),
        "relative links resolve against the file's own directory"
    );
    assert!(body.contains(r#"src="/demo/raw/main/docs/pic.png""#));
}

#[tokio::test]
async fn a_markdown_blob_can_still_be_fetched_raw() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("doc.md"), "# Title\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (status, raw) = get(root, "/demo/raw/main/doc.md").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(raw, "# Title\n");
}

#[tokio::test]
async fn a_readme_cannot_inject_script() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(
        work.join("README.md"),
        "<script>alert(1)</script>\n\n[x](javascript:alert(2))\n",
    )
    .expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (_, body) = get(root, "/demo").await;

    assert!(!body.contains("<script"));
    assert!(!body.contains("javascript:"));
}

#[tokio::test]
async fn submodule_changes_are_described_not_diffed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let inner = root.join("inner");
    let work = root.join("work");
    std::fs::create_dir_all(&inner).expect("create inner");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&inner, &["init", "--initial-branch", "main", "."]);
    std::fs::write(inner.join("a.txt"), "hello\n").expect("write");
    common::git(&inner, &["add", "."]);
    common::commit(&inner, "inner commit", 1_700_000_000);

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("top.txt"), "top\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);
    common::git(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            inner.to_str().expect("utf-8"),
            "vendor",
        ],
    );
    common::commit(&work, "add submodule", 1_700_000_100);
    let head = common::capture(&work, &["rev-parse", "HEAD"]);

    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );

    let (status, body) = get(root, &format!("/demo/commit/{head}")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Submodule pointer changed"));
    assert!(!body.contains("not a file"));
    assert!(!body.contains("unreadable"));
}

#[tokio::test]
async fn the_stylesheet_url_changes_with_its_content() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (_, body) = get(tmp.path(), "/").await;

    let href = body
        .split(r#"<link rel="stylesheet" href=""#)
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("stylesheet link");

    assert!(href.starts_with("/static/"), "{href}");
    assert!(href.ends_with("/style.css"), "{href}");

    let (status, css) = get(tmp.path(), href).await;
    assert_eq!(status, StatusCode::OK);
    assert!(css.contains("--bg:"));
}

#[tokio::test]
async fn a_subdirectory_readme_renders_below_its_listing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(work.join("benchmarks")).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("README.md"), "# Root readme\n").expect("write");
    std::fs::write(
        work.join("benchmarks/README.md"),
        "# Benchmarks\n\n[result](./out.txt)\n",
    )
    .expect("write");
    std::fs::write(work.join("benchmarks/out.txt"), "numbers\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (status, body) = get(root, "/demo/tree/main/benchmarks").await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"<h1 id="benchmarks">Benchmarks</h1>"#),
        "readme is rendered"
    );
    assert!(
        !body.contains("Root readme"),
        "the directory's own readme is used, not the root one"
    );
    assert!(
        body.contains(r#"href="/demo/blob/main/benchmarks/out.txt""#),
        "relative links resolve inside the subdirectory"
    );

    let listing = body.find("out.txt").expect("tree entry");
    let readme = body
        .find(r#"<h1 id="benchmarks">Benchmarks</h1>"#)
        .expect("readme");
    assert!(listing < readme, "the readme sits below the folder list");
}

#[tokio::test]
async fn a_directory_without_a_readme_renders_only_the_listing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("README.md"), "# Root readme\n").expect("write");
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (status, body) = get(root, "/demo/tree/main/src").await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("main.rs"));
    assert!(
        !body.contains("Root readme"),
        "no readme leaks in from above"
    );
    assert!(!body.contains(r#"class="readme""#));
}

#[tokio::test]
async fn a_commit_reports_how_many_lines_changed() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fixture = fixture(tmp.path());

    let (status, body) = get(tmp.path(), &format!("/demo/commit/{}", fixture.head)).await;
    let text = text_of(&body);

    assert_eq!(status, StatusCode::OK);

    // keep.txt: one line each way. gone.txt: one removed. added.txt: one added.
    assert!(
        text.contains("3 files changed"),
        "expected a file count in: {text}"
    );
    assert!(text.contains("+2"), "expected two added lines in: {text}");
    assert!(text.contains("-2"), "expected two removed lines in: {text}");
}

#[tokio::test]
async fn a_binary_change_contributes_no_line_counts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("data.bin"), [0u8, 1, 2, 0, 3]).expect("write");
    std::fs::write(work.join("notes.txt"), "one\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "add files", 1_700_000_000);
    let head = common::capture(&work, &["rev-parse", "HEAD"]);
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (status, body) = get(root, &format!("/demo/commit/{head}")).await;
    let text = text_of(&body);

    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("2 files changed"));
    assert!(text.contains("+1"), "only the text file counts: {text}");
    assert!(body.contains("Binary file, not shown."));
}

#[tokio::test]
async fn a_commit_lists_changed_files_not_changed_directories() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = root.join("work");
    std::fs::create_dir_all(work.join("client/nested")).expect("create work tree");

    common::git(&work, &["init", "--initial-branch", "main", "."]);
    std::fs::write(work.join("client/package.json"), "{}\n").expect("write");
    std::fs::write(work.join("client/nested/deep.txt"), "one\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);

    std::fs::write(work.join("client/package.json"), "{ }\n").expect("write");
    std::fs::write(work.join("client/nested/deep.txt"), "two\n").expect("write");
    common::git(&work, &["add", "-A"]);
    common::commit(&work, "edit nested files", 1_700_000_100);
    let head = common::capture(&work, &["rev-parse", "HEAD"]);

    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");

    let (status, body) = get(root, &format!("/demo/commit/{head}")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("client/package.json"));
    assert!(body.contains("client/nested/deep.txt"));

    // the directories holding those files are not changes of their own
    assert!(
        !body.contains(r#"href="/demo/blob/main/client"><"#),
        "the client directory should not be listed"
    );
    assert!(
        !body.contains(r#"href="/demo/blob/main/client/nested"><"#),
        "the nested directory should not be listed"
    );
    assert!(
        text_of(&body).contains("2 files changed"),
        "only the two files count: {}",
        text_of(&body)
    );
    assert!(
        !body.contains("Contents are not available"),
        "no directory should fall through as unreadable"
    );
}

/// Turns `root/work` into the bare repository the server sees as `demo`.
fn publish(root: &Path) {
    let work = root.join("work");
    common::git(
        root,
        &["clone", "--bare", work.to_str().expect("utf-8"), "demo.git"],
    );
    std::fs::remove_dir_all(&work).expect("cleanup");
}

fn start_work(root: &Path) -> std::path::PathBuf {
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("create work tree");
    common::git(&work, &["init", "--initial-branch", "main", "."]);
    work
}

#[tokio::test]
async fn paging_through_a_merged_history_shows_every_commit_once() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = start_work(root);
    let commit = |message: &str, timestamp| {
        let args = ["commit", "--allow-empty", "-m", message];
        common::git_at(&work, &args, timestamp);
    };

    // two branches of 40 commits each, so both are still open at commit 50
    commit("base", 1_700_000_000);
    common::git(&work, &["checkout", "-b", "side"]);
    for i in 0..40 {
        commit(&format!("side-{i}."), 1_700_000_100 + i * 10);
    }
    common::git(&work, &["checkout", "main"]);
    for i in 0..40 {
        commit(&format!("main-{i}."), 1_700_000_105 + i * 10);
    }
    let merge = ["merge", "--no-ff", "-m", "merge side", "side"];
    common::git_at(&work, &merge, 1_700_001_000);
    publish(root);

    let mut pages = String::new();
    let mut next = Some("/demo/log/main".to_owned());
    let mut count = 0;
    while let Some(uri) = next {
        let (status, body) = get(root, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        next = body
            .split_once(r#"">older</a>"#)
            .and_then(|(before, _)| before.rsplit_once(r#"href=""#))
            .map(|(_, href)| href.to_owned());
        pages.push_str(&body);
        count += 1;
        assert!(count <= 2, "82 commits fit on two pages");
    }

    assert_eq!(count, 2);
    for i in 0..40 {
        for branch in ["side", "main"] {
            let cell = format!("<td>{branch}-{i}.</td>");
            assert_eq!(pages.matches(&cell).count(), 1, "{cell}");
        }
    }
    assert_eq!(pages.matches("<td>base</td>").count(), 1);
    assert_eq!(pages.matches("<td>merge side</td>").count(), 1);
}

#[tokio::test]
async fn an_annotated_tag_works_as_a_revision() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = start_work(root);
    std::fs::write(work.join("a.txt"), "hello\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "tagged commit", 1_700_000_000);
    common::git(&work, &["tag", "-a", "v1", "-m", "release"]);
    common::git(&work, &["tag", "-a", "nested", "-m", "again", "v1"]);
    common::git(&work, &["tag", "-a", "tree", "-m", "a tree", "HEAD^{tree}"]);
    publish(root);

    for tag in ["v1", "nested"] {
        for (section, expected) in [
            ("tree/{}", "a.txt"),
            ("blob/{}/a.txt", "hello"),
            ("log/{}", "tagged commit"),
            ("commit/{}", "tagged commit"),
        ] {
            let uri = format!("/demo/{}", section.replace("{}", tag));
            let (status, body) = get(root, &uri).await;
            assert_eq!(status, StatusCode::OK, "{uri}");
            assert!(body.contains(expected), "{uri}");
        }
    }

    let (status, _) = get(root, "/demo/log/tree").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a tag without a commit");
}

#[tokio::test]
async fn a_commit_with_too_many_files_says_what_is_missing() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = start_work(root);
    for i in 0..git::MAX_DIFF_FILES + 5 {
        std::fs::write(work.join(format!("f{i:04}.txt")), format!("{i}\n")).expect("write");
    }
    common::git(&work, &["add", "."]);
    common::commit(&work, "many files", 1_700_000_000);
    publish(root);

    let (status, body) = get(root, "/demo/commit/main").await;
    let text = text_of(&body);

    assert_eq!(status, StatusCode::OK);
    assert!(text.contains("305 files changed"));
    assert!(text.contains("Only the first 300 files are listed."));
    assert!(text.contains("Line counts cover only the diffs shown."));
    assert!(body.contains("f0299.txt"));
    assert!(!body.contains("f0300.txt"));
}

#[tokio::test]
async fn a_commit_with_too_many_lines_leaves_out_whole_diffs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = start_work(root);
    let long = "x\n".repeat(git::MAX_DIFF_LINES - 10);
    std::fs::write(work.join("a.txt"), &long).expect("write");
    std::fs::write(work.join("b.txt"), &long).expect("write");
    std::fs::write(work.join("c.txt"), "short\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "long files", 1_700_000_000);
    publish(root);

    let (_, body) = get(root, "/demo/commit/main").await;
    let text = text_of(&body);

    assert!(text.contains("3 files changed, +19991"), "a.txt and c.txt");
    assert!(text.contains("1 diff left out."));
    assert!(text.contains("Diff left out because the commit is too large."));
    assert!(text.contains("+short"), "a later file that fits is shown");
}

#[tokio::test]
async fn a_commit_with_too_many_bytes_leaves_out_whole_diffs() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = start_work(root);
    for i in 0..10 {
        let line = i.to_string().repeat(git::MAX_RENDER_BYTES);
        std::fs::write(work.join(format!("{i}.txt")), line).expect("write");
    }
    common::git(&work, &["add", "."]);
    common::commit(&work, "wide files", 1_700_000_000);
    publish(root);

    let (_, body) = get(root, "/demo/commit/main").await;
    let text = text_of(&body);

    assert!(text.contains("10 files changed, +8"));
    assert!(text.contains("2 diffs left out."));
}

#[tokio::test]
async fn a_deleted_file_links_to_the_parent_commit() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let fixture = fixture(tmp.path());

    let (_, body) = get(tmp.path(), "/demo/commit/main").await;
    let link = format!("/demo/blob/{}/gone.txt", fixture.root_commit);

    assert!(body.contains(&format!(r#"href="{link}""#)), "{body}");
    assert!(body.contains(r#"href="/demo/blob/main/keep.txt""#));

    let (status, blob) = get(tmp.path(), &link).await;
    assert_eq!(status, StatusCode::OK);
    assert!(blob.contains("delete me"));
}

#[tokio::test]
async fn a_directory_under_blob_redirects_to_the_tree() {
    let tmp = tempfile::tempdir().expect("tempdir");
    fixture(tmp.path());

    let config = Arc::new(Config::new(tmp.path(), "test".to_owned()).expect("config"));
    let response = web::router(config)
        .oneshot(
            Request::builder()
                .uri("/demo/blob/main/src")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");

    assert_eq!(response.status(), StatusCode::TEMPORARY_REDIRECT);
    assert_eq!(response.headers()["location"], "/demo/tree/main/src");
}

#[tokio::test]
async fn renames_are_found_by_similarity_until_a_commit_gets_too_large() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let work = start_work(root);
    let lines: String = (0..20).map(|i| format!("line {i}\n")).collect();
    std::fs::write(work.join("edited.txt"), &lines).expect("write");
    std::fs::write(work.join("exact.txt"), "same\n").expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "initial", 1_700_000_000);

    common::git(&work, &["mv", "edited.txt", "edited-moved.txt"]);
    common::git(&work, &["mv", "exact.txt", "exact-moved.txt"]);
    std::fs::write(work.join("edited-moved.txt"), format!("{lines}more\n")).expect("write");
    common::git(&work, &["add", "."]);
    common::commit(&work, "small", 1_700_000_100);
    common::git(&work, &["tag", "small"]);

    std::fs::write(work.join("huge.bin"), vec![0; 33 << 20]).expect("write");
    common::git(&work, &["add", "."]);
    common::git(&work, &["commit", "--amend", "-m", "large"]);
    publish(root);

    let (_, small) = get(root, "/demo/commit/small").await;
    assert!(small.contains("(from edited.txt)"));
    assert!(small.contains("(from exact.txt)"));

    let (_, large) = get(root, "/demo/commit/main").await;
    assert!(!large.contains("(from edited.txt)"));
    assert!(large.contains("(from exact.txt)"));
}
