use gpui_kit::SharedString;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Theme {
    file_names: HashMap<String, [String; 2]>,
    file_extensions: HashMap<String, [String; 2]>,
    icons: HashMap<String, String>,
}

static THEME: LazyLock<Theme> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../../app/assets/material-file-icons/theme.json"
    ))
    .expect("bundled Material Icon Theme")
});

fn icon_name(name: &str, is_link: bool, dark: bool) -> &'static str {
    let name = name.to_ascii_lowercase();
    let icons = THEME.file_names.get(&name).or_else(|| {
        // Prefer compound extensions such as test.ts over ts.
        name.match_indices('.')
            .find_map(|(i, _)| THEME.file_extensions.get(&name[i + 1..]))
    });
    match icons {
        Some([normal, light]) => {
            if dark {
                normal
            } else {
                light
            }
        }
        None if is_link => "url",
        None => "file",
    }
}

pub fn file_icon_path(name: &str, is_link: bool) -> SharedString {
    let key = icon_name(name, is_link, crate::theme::palette().shade.is_dark());
    format!("material-files/{key}.svg").into()
}

pub(super) fn svg(name: &str) -> Option<&'static [u8]> {
    THEME
        .icons
        .get(name.strip_suffix(".svg")?)
        .map(String::as_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::AppAssets;
    use gpui_kit::AssetSource;

    #[test]
    fn material_icons_follow_filenames_extensions_and_theme() {
        for (name, link, key) in [
            ("Example.JAVA", false, "java"),
            ("notes.pdf", false, "pdf"),
            ("example.test.ts", false, "test-ts"),
            ("Dockerfile", false, "docker"),
            ("Reading", true, "url"),
            ("unknown", false, "file"),
        ] {
            assert_eq!(icon_name(name, link, true), key);
            let path = file_icon_path(name, link);
            assert!(AppAssets.load(&path).unwrap().unwrap().starts_with(b"<svg"));
        }
        assert_eq!(icon_name("config.toml", false, false), "toml_light");
        for pair in THEME
            .file_names
            .values()
            .chain(THEME.file_extensions.values())
        {
            for key in pair {
                assert!(THEME.icons.contains_key(key), "{key}");
            }
        }
    }
}
