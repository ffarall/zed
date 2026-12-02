use std::collections::BTreeMap;

use gpui::SharedString;

/// A row of a pull request's list of changed files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileListEntry {
    Directory {
        path: SharedString,
        name: SharedString,
        depth: usize,
    },
    File {
        index: usize,
        depth: usize,
    },
}

#[derive(Default)]
struct DirectoryNode<'a> {
    directories: BTreeMap<&'a str, DirectoryNode<'a>>,
    files: Vec<(&'a str, usize)>,
}

/// Lists changed files in their given order or, like VS Code's tree layout, nested in their
/// folders with folders first and chains of folders that only contain one folder merged into
/// a single row.
pub(crate) fn file_list_entries(
    paths: &[&str],
    tree_view: bool,
    is_collapsed: impl Fn(&str) -> bool,
) -> Vec<FileListEntry> {
    if !tree_view {
        return (0..paths.len())
            .map(|index| FileListEntry::File { index, depth: 0 })
            .collect();
    }
    let mut root = DirectoryNode::default();
    for (index, path) in paths.iter().enumerate() {
        let mut components: Vec<&str> = path
            .split('/')
            .filter(|component| !component.is_empty())
            .collect();
        let file_name = components.pop().unwrap_or(*path);
        let mut node = &mut root;
        for component in components {
            node = node.directories.entry(component).or_default();
        }
        node.files.push((file_name, index));
    }
    let mut entries = Vec::with_capacity(paths.len());
    flatten(&root, "", 0, &is_collapsed, &mut entries);
    entries
}

/// The order in which the changed files appear in the file list, ignoring collapsed folders.
pub(crate) fn file_order(paths: &[&str], tree_view: bool) -> Vec<usize> {
    file_list_entries(paths, tree_view, |_| false)
        .into_iter()
        .filter_map(|entry| match entry {
            FileListEntry::File { index, .. } => Some(index),
            FileListEntry::Directory { .. } => None,
        })
        .collect()
}

/// Whether a file is somewhere inside a folder, as listed by [`file_list_entries`].
pub(crate) fn is_in_directory(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn flatten(
    node: &DirectoryNode,
    parent_path: &str,
    depth: usize,
    is_collapsed: &impl Fn(&str) -> bool,
    entries: &mut Vec<FileListEntry>,
) {
    for (name, directory) in &node.directories {
        let mut names = vec![*name];
        let mut directory = directory;
        while directory.files.is_empty()
            && directory.directories.len() == 1
            && let Some((child_name, child)) = directory.directories.iter().next()
        {
            names.push(*child_name);
            directory = child;
        }
        let name = names.join("/");
        let path = if parent_path.is_empty() {
            name.clone()
        } else {
            format!("{parent_path}/{name}")
        };
        let collapsed = is_collapsed(&path);
        entries.push(FileListEntry::Directory {
            path: path.clone().into(),
            name: name.into(),
            depth,
        });
        if !collapsed {
            flatten(directory, &path, depth + 1, is_collapsed, entries);
        }
    }
    let mut files = node.files.clone();
    files.sort_by_key(|(name, _)| *name);
    entries.extend(
        files
            .into_iter()
            .map(|(_, index)| FileListEntry::File { index, depth }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn render(paths: &[&str], entries: &[FileListEntry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| match entry {
                FileListEntry::Directory { name, depth, .. } => {
                    format!("{}{name}/", "  ".repeat(*depth))
                }
                FileListEntry::File { index, depth } => {
                    let name = paths[*index].rsplit('/').next().unwrap_or_default();
                    format!("{}{name}", "  ".repeat(*depth))
                }
            })
            .collect()
    }

    const PATHS: &[&str] = &[
        "src/client.rs",
        "README.md",
        "crates/editor/src/editor.rs",
        "crates/editor/src/element.rs",
        "crates/editor/Cargo.toml",
        "src/api/retry.rs",
        "docs/guide/setup.md",
    ];

    #[test]
    fn test_tree_nests_files_in_folders() {
        let entries = file_list_entries(PATHS, true, |_| false);
        assert_eq!(
            render(PATHS, &entries),
            vec![
                "crates/editor/",
                "  src/",
                "    editor.rs",
                "    element.rs",
                "  Cargo.toml",
                "docs/guide/",
                "  setup.md",
                "src/",
                "  api/",
                "    retry.rs",
                "  client.rs",
                "README.md",
            ]
        );
        assert_eq!(
            entries.first(),
            Some(&FileListEntry::Directory {
                path: "crates/editor".into(),
                name: "crates/editor".into(),
                depth: 0,
            })
        );
        assert!(entries.contains(&FileListEntry::Directory {
            path: "src/api".into(),
            name: "api".into(),
            depth: 1,
        }));
    }

    #[test]
    fn test_collapsed_folders_hide_their_contents() {
        let entries = file_list_entries(PATHS, true, |path| {
            path == "crates/editor" || path == "src/api"
        });
        assert_eq!(
            render(PATHS, &entries),
            vec![
                "crates/editor/",
                "docs/guide/",
                "  setup.md",
                "src/",
                "  api/",
                "  client.rs",
                "README.md",
            ]
        );
    }

    #[test]
    fn test_is_in_directory() {
        assert!(is_in_directory(
            "crates/editor/src/editor.rs",
            "crates/editor"
        ));
        assert!(is_in_directory("crates/editor/Cargo.toml", "crates/editor"));
        assert!(!is_in_directory(
            "crates/editor_extensions/lib.rs",
            "crates/editor"
        ));
        assert!(!is_in_directory("crates/editor", "crates/editor"));
    }

    #[test]
    fn test_list_keeps_the_given_order() {
        let entries = file_list_entries(PATHS, false, |_| true);
        assert_eq!(
            entries,
            (0..PATHS.len())
                .map(|index| FileListEntry::File { index, depth: 0 })
                .collect::<Vec<_>>()
        );
        assert_eq!(file_order(PATHS, false), vec![0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(file_order(PATHS, true), vec![2, 3, 4, 6, 5, 0, 1]);
    }
}
