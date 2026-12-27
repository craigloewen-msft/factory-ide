//! The work item page's header (title, stepper, actions) must scroll away on
//! every screen, not stay pinned over the evidence. On a small or short screen
//! the page must scroll as one: the rail must not be a second scroller with a
//! guessed height. Pinning the rail is only allowed inside a media query that
//! guarantees both width and height.

fn floor() -> String {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../style/factory/_floor.scss"
    ))
    .expect("read _floor.scss")
}

/// Every rule written at column 0 (so not inside a media query) that opens
/// with `selector`, as its balanced block.
fn unconditional_blocks(scss: &str, selector: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut offset = 0;
    for line in scss.split_inclusive('\n') {
        if line.starts_with(selector) {
            let rest = &scss[offset..];
            let mut depth = 0;
            for (i, c) in rest.char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            out.push(rest[..=i].to_string());
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        offset += line.len();
    }
    out
}

#[test]
fn item_header_is_not_pinned_on_every_screen() {
    let scss = floor();
    let blocks = unconditional_blocks(&scss, ".item-top {");
    assert!(!blocks.is_empty(), "expected an .item-top rule");
    for b in blocks {
        assert!(!b.contains("sticky"),
            "the work item header must scroll away on small/short screens; it is pinned unconditionally: {b}");
    }
}

#[test]
fn item_rail_is_not_a_fixed_height_sticky_scroller_on_every_screen() {
    let scss = floor();
    let blocks = unconditional_blocks(&scss, ".item-rail {");
    assert!(!blocks.is_empty(), "expected an .item-rail rule");
    for b in blocks {
        assert!(
            !b.split(".rail-tabs").next().unwrap().contains("sticky"),
            "the rail must not be pinned unconditionally: {b}"
        );
        assert!(
            !b.split(".rail-tabs")
                .next()
                .unwrap()
                .contains("100vh - 300px"),
            "the rail must not use a guessed viewport height outside a sized media query: {b}"
        );
    }
}

/// Every rule that opens with `selector`, inside a media query or not.
fn all_blocks(scss: &str, selector: &str) -> Vec<String> {
    let flat: Vec<&str> = scss.lines().map(str::trim_start).collect();
    unconditional_blocks(&flat.join("\n"), selector)
}

/// The header holds the whole action box, so pinning it covers half or more of
/// the evidence being reviewed, even on a large screen.
#[test]
fn item_header_scrolls_away_on_large_screens_too() {
    let blocks = all_blocks(&floor(), ".item-top {");
    assert!(!blocks.is_empty(), "expected an .item-top rule");
    for b in blocks {
        assert!(
            !b.contains("sticky") && !b.contains("fixed"),
            "the work item header must scroll away on every screen; it is pinned: {b}"
        );
    }
}

/// With no header pinned above it, a pinned rail belongs at the top of the
/// page, not below a guessed header height.
#[test]
fn pinned_item_rail_leaves_no_room_for_a_header() {
    for b in all_blocks(&floor(), ".item-rail {") {
        let own = b.split(".rail-tabs").next().unwrap();
        assert!(
            !own.contains("sticky") || own.contains(" top: 0;"),
            "the pinned rail must sit at the top of the page: {b}"
        );
    }
}
