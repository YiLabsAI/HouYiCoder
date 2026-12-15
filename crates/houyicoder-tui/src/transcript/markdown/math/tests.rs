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
    assert_eq!(to_ascii("$\\alpha + 1$"), "$\\alpha + 1$");
}

#[test]
fn test_shell_vars_kept() {
    let ps = r"Compare $env:APPDATA\a and $env:LOCALAPPDATA\b";
    assert_eq!(to_ascii(ps), ps);
    let awk = r#"awk '{print $1 "\t" $2}'"#;
    assert_eq!(to_ascii(awk), awk);
    let find_cmd = r"find $DIR -exec echo {} \; && echo $OUT";
    assert_eq!(to_ascii(find_cmd), find_cmd);
}

#[test]
fn test_table_and_prefix_kept() {
    let row = "| $a | b \\times c$ |";
    assert_eq!(to_ascii(row), row);
    assert_eq!(to_ascii("$\\top \\times x$"), "\\top * x");
    assert_eq!(to_ascii("costs $5 and $m \\times n$"), "costs $5 and m * n");
}
