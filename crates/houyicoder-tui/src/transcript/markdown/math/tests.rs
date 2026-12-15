use super::*;

#[test]
fn test_times_maps_to_star() {
    assert_eq!(to_ascii("width $m \\times n$ cells"), "width m * n cells");
}

#[test]
fn test_comparisons_map() {
    assert_eq!(to_ascii("$a \\leq b$ and $c \\neq d$"), "a <= b and c != d");
}

#[test]
fn test_frac_alias_forms() {
    assert_eq!(to_ascii("$\\frac{a}{b}$"), "a/b");
    assert_eq!(to_ascii("$\\sqrt{x+1}$"), "sqrt(x+1)");
}

#[test]
fn test_display_delimiters() {
    assert_eq!(to_ascii("$$a \\leq b$$"), "a <= b");
    assert_eq!(to_ascii("\\(x \\to y\\)"), "x -> y");
    assert_eq!(to_ascii("\\[a \\pm b\\]"), "a +- b");
}

#[test]
fn test_glued_words_gain_space() {
    assert_eq!(to_ascii("a$m \\times n$b"), "a m * n b");
}

#[test]
fn test_money_kept() {
    assert_eq!(to_ascii("costs $5.00 and $6"), "costs $5.00 and $6");
}

#[test]
fn test_windows_path_kept() {
    assert_eq!(to_ascii(r"C:\Users\me\src"), r"C:\Users\me\src");
}

#[test]
fn test_utf8_body_maps() {
    assert_eq!(to_ascii("$α \\times β$"), "α * β");
}

#[test]
fn test_unclosed_span_kept() {
    assert_eq!(to_ascii("half $x \\times"), "half $x \\times");
}

#[test]
fn test_unknown_command_stays() {
    assert_eq!(to_ascii("$\\alpha + 1$"), "\\alpha + 1");
}
