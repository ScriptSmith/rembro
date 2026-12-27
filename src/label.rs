//! Gives a browser window here its target's name and a color, so that windows for different
//! targets can be told apart. Pages can't read either.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::json;

use crate::browser::Family;
use crate::target::Target;
use crate::util::fnv64;

/// Names the target that a profile's windows are labelled with.
const LABEL: &str = "rembro-label";
/// How much of a folder's name Chromium shows in the bookmarks bar.
const FOLDER_WIDTH: usize = 14;
/// Red, ochre, green, teal, blue and purple, which look different in Chromium's light and dark modes.
const COLORS: [u32; 6] = [0xc0392b, 0xb7950b, 0x1e8449, 0x117a8b, 0x1f5fbf, 0x7d3c98];

/// Labels a profile that no browser has used yet. After that, its look is the user's to change.
pub fn apply(profile: &Path, family: Family, target: &Target, name: &str) -> io::Result<()> {
    if ["Local State", "Default", "prefs.js", "user.js"].iter().any(|f| profile.join(f).exists()) {
        return Ok(());
    }
    let color = color(target);
    let files = match family {
        Family::Chromium => chromium(name, color),
        Family::Firefox => firefox(name, color),
        _ => return Ok(()),
    };
    for (path, text) in files {
        let path = profile.join(path);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, text)?;
    }
    fs::write(profile.join(LABEL), name)
}

/// The target that the profile's windows name, if rembro labelled them.
pub fn read(profile: &Path) -> Option<String> {
    fs::read_to_string(profile.join(LABEL)).ok()
}

/// Whether a label names this target. Different targets can have the same slug, and share a
/// kept profile.
pub fn names(label: &str, target: &Target) -> bool {
    Target::parse(label).is_ok_and(|t| t == *target)
}

fn color(target: &Target) -> u32 {
    COLORS[(fnv64(target.slug().as_bytes()) % COLORS.len() as u64) as usize]
}

/// Splits a name into parts that Chromium shows whole, if it has separators to split it at.
fn parts(name: &str) -> Vec<String> {
    let words = name.split_inclusive([':', '/', ',', ' ']).flat_map(|word| {
        let long = word.chars().count() > FOLDER_WIDTH;
        word.split_inclusive(move |c| long && ".@-_".contains(c))
    });
    let mut parts: Vec<String> = Vec::new();
    for word in words {
        match parts.last_mut() {
            Some(part) if part.chars().count() + word.trim_end().chars().count() <= FOLDER_WIDTH => part.push_str(word),
            _ => parts.push(word.into()),
        }
    }
    parts
}

/// The name goes in the bookmarks bar, as folders, since Chromium has no other place for it
/// that is always in view.
fn chromium(name: &str, color: u32) -> Vec<(&'static str, String)> {
    let preferences = json!({
        "bookmark_bar": { "show_on_all_tabs": true, "show_apps_shortcut": false, "show_tab_groups": false },
        // An opaque color as a signed number, in the tonal palette, light or dark as the system is.
        "browser": { "theme": {
            "user_color2": (0xff00_0000 | color) as i32, "color_variant2": 1, "color_scheme2": 0,
        } },
        "extensions": { "theme": { "id": "user_color_theme_id", "system_theme": 0 } },
        // Chrome installs its own extensions only in new profiles, and takes one that has
        // preferences for an old one. Pages can tell whether a Chrome has them.
        "profile": { "name": name, "created_by_version": "9999.0.0.0" },
    });
    let state = json!({ "profile": {
        "info_cache": { "Default": {
            "name": name, "is_using_default_name": false, "avatar_icon": "chrome://theme/IDR_PROFILE_AVATAR_26",
        } },
        "last_used": "Default",
    } });
    let folder = |id: usize, name: &str, children: Vec<serde_json::Value>| {
        let id = id.to_string();
        json!({ "type": "folder", "id": id, "name": name, "guid": "", "date_added": "0", "children": children })
    };
    let label = parts(name).iter().enumerate().map(|(n, part)| folder(4 + n, part.trim_end(), Vec::new())).collect();
    let bookmarks = json!({ "version": 1, "checksum": "", "roots": {
        "bookmark_bar": folder(1, "Bookmarks bar", label),
        "other": folder(2, "Other bookmarks", Vec::new()),
        "synced": folder(3, "Mobile bookmarks", Vec::new()),
    } });
    vec![
        ("Default/Preferences", preferences.to_string()),
        ("Default/Bookmarks", bookmarks.to_string()),
        ("Local State", state.to_string()),
    ]
}

/// How many characters Firefox's toolbar has room for in one line, and in each of two smaller ones.
const LINE: usize = 22;
const SMALL_LINE: usize = 36;

/// Splits a long name into two lines at the best separator that leaves both short enough. A name
/// that is too long for that loses its middle, since names mostly differ at the end.
fn lines(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= LINE {
        return vec![name.into()];
    }
    let longer = |at: &usize| (*at).max(chars.len() - at);
    let text = |part: &[char]| part.iter().collect::<String>().trim().to_string();
    for separators in [",", " /:", ".@-_"] {
        let ends = (1..chars.len()).filter(|&at| separators.contains(chars[at - 1]));
        if let Some(at) = ends.min_by_key(longer).filter(|at| longer(at) <= SMALL_LINE) {
            return vec![text(&chars[..at]), text(&chars[at..])];
        }
    }
    if chars.len() <= 2 * SMALL_LINE {
        let (start, end) = chars.split_at(chars.len().div_ceil(2));
        return vec![text(start), text(end)];
    }
    let (start, end) = (&chars[..SMALL_LINE - 1], &chars[chars.len() - (SMALL_LINE - 1)..]);
    vec![format!("{}…", text(start)), format!("…{}", text(end))]
}

/// The name is part of the menu button at the end of the toolbar, since Firefox counts the room
/// that its buttons take when it moves some of them out of a narrow window's toolbar. In windows
/// too narrow for that, such as popups, the name would cover the buttons and the address, so they
/// have only the color.
fn firefox(name: &str, color: u32) -> Vec<(&'static str, String)> {
    let lines = lines(name);
    let size = if lines.len() > 1 { "0.8em" } else { "1em" };
    let content = lines.iter().map(|l| css_string(l)).collect::<Vec<_>>().join("\\a ");
    let css = format!(
        "/* rembro wrote this when it created the profile, and leaves it alone since. */\n\
         :root:not([lwtheme]) #navigator-toolbox {{\n\
         \x20 background-color: light-dark(color-mix(in srgb, #{color:06x} 20%, white), \
         color-mix(in srgb, #{color:06x} 35%, black)) !important;\n\
         }}\n\
         :root:not([lwtheme]) #nav-bar {{ background-color: transparent !important; }}\n\
         #PanelUI-button {{ align-items: center; }}\n\
         #PanelUI-button::after {{\n\
         \x20 content: \"{content}\";\n\
         \x20 box-sizing: border-box;\n\
         \x20 max-width: 30vw;\n\
         \x20 margin-inline: 6px;\n\
         \x20 padding: 1px 10px;\n\
         \x20 border-radius: 10px;\n\
         \x20 overflow: hidden;\n\
         \x20 text-overflow: ellipsis;\n\
         \x20 white-space: pre;\n\
         \x20 font-size: {size};\n\
         \x20 font-weight: 600;\n\
         \x20 line-height: 1.25;\n\
         \x20 color: white;\n\
         \x20 background-color: #{color:06x};\n\
         }}\n\
         @media (max-width: 659px) {{ #PanelUI-button::after {{ display: none; }} }}\n"
    );
    let prefs = "user_pref(\"toolkit.legacyUserProfileCustomizations.stylesheets\", true);\n";
    vec![("chrome/userChrome.css", css), ("prefs.js", prefs.into())]
}

/// Text for a string in CSS, with all but the plainest characters as escapes.
fn css_string(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || " -_.,:/@".contains(c);
    text.chars().map(|c| if plain(c) { c.to_string() } else { format!("\\{:x} ", c as u32) }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        let color = |target: &str| color(&Target::parse(target).unwrap());
        assert_eq!(color("docker:web"), color("docker://web"));
        let used: std::collections::HashSet<u32> = (0..100).map(|n| color(&format!("docker:web-{n}"))).collect();
        assert_eq!(used.len(), COLORS.len());
    }

    #[test]
    fn names_in_parts() {
        for (name, expected) in [
            ("docker:web", &["docker:web"][..]),
            ("docker:shop-web-1", &["docker:", "shop-web-1"]),
            ("ssh:bastion,ssh:box,docker:web", &["ssh:bastion,", "ssh:box,", "docker:web"]),
            ("ssh:me@app.production.example.com", &["ssh:me@app.", "production.", "example.com"]),
            ("k8s:@prod/shop/deploy/api", &["k8s:@prod/", "shop/deploy/", "api"]),
            ("exec:docker compose exec -T web", &["exec:docker ", "compose exec ", "-T web"]),
            ("sbx:averylongnamewithoutseparators", &["sbx:", "averylongnamewithoutseparators"]),
        ] {
            assert_eq!(parts(name), expected);
        }
    }

    #[test]
    fn names_in_lines() {
        for (name, expected) in [
            ("docker:shop-web-1", &["docker:shop-web-1"][..]),
            (
                "ssh:deploy@bastion.example.com,ssh:prod,docker:web",
                &["ssh:deploy@bastion.example.com,", "ssh:prod,docker:web"],
            ),
            ("k8s:staging/payments-api-7d9f8b6c5-x2x4z", &["k8s:staging/", "payments-api-7d9f8b6c5-x2x4z"]),
            ("exec:docker compose exec -T web", &["exec:docker", "compose exec -T web"]),
            ("sbx:averylongnamewithoutseparators", &["sbx:", "averylongnamewithoutseparators"]),
            (&"é".repeat(41), &[&"é".repeat(21), &"é".repeat(20)]),
            (
                &format!("{}{}", "a".repeat(50), "b".repeat(50)),
                &[&format!("{}…", "a".repeat(35)), &format!("…{}", "b".repeat(35))],
            ),
        ] {
            assert_eq!(lines(name), expected);
        }
    }

    #[test]
    fn labels_that_name_a_target() {
        let names = |label: &str, target: &str| names(label, &Target::parse(target).unwrap());
        assert!(names("docker:web", "docker://web"));
        // These two share a slug.
        assert!(!names("k8s:shop/api", "k8s:shop-api"));
    }

    #[test]
    fn css_strings() {
        assert_eq!(css_string("k8s:@prod/shop/api"), "k8s:@prod/shop/api");
        assert_eq!(css_string("exec:sh -c \"a\\b\"\n*/é"), "exec:sh -c \\22 a\\5c b\\22 \\a \\2a /\\e9 ");
    }
}
