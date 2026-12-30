//! Both surfaces see the same Git identity. Each publishes into a private bare repository.

use std::path::Path;
use yunta_workspace::git::HermeticGit;

pub(super) fn attach_origin(root: &Path, checkout: &Path, label: &str) {
    let git = HermeticGit::new(
        root.join(format!("{label}-remote")),
        &yunta_testkit::host::path_var(),
    )
    .unwrap();
    let bare = root.join(format!("{label}-sink.git"));
    let sink = bare.to_str().unwrap();
    git.run(checkout, &["init", "--bare", sink]).unwrap();
    git.run(
        checkout,
        &[
            "remote",
            "add",
            "origin",
            "https://git.example/acme/parity.git",
        ],
    )
    .unwrap();
    git.run(checkout, &["remote", "set-url", "--push", "origin", sink])
        .unwrap();
}
