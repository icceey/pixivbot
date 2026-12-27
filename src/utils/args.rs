//! Command argument parsing utilities.
//!
//! Extracts an optional leading channel parameter (`ch=<id>` or `channel=<id>`)
//! from command arguments while leaving command-specific options untouched.

/// Result of extracting an optional leading channel parameter from command arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedArgs<'a> {
    /// Leading `ch=` or `channel=` target when non-empty.
    pub channel: Option<&'a str>,
    /// Remaining arguments after stripping leading `ch=` / `channel=` tokens.
    pub remaining: &'a str,
}

/// Parse command arguments, stripping only leading `ch=<target>` / `channel=<target>` tokens.
///
/// Command-specific `key=value` options (such as `rating=s`, `order=score`, `scale=day`,
/// `cat=doujinshi`, `telegraph=on`, or `v=3000`) remain in `remaining`.
pub fn parse_args(args: &str) -> ParsedArgs<'_> {
    let mut channel = None;
    let mut input = args.trim_start();

    loop {
        let (token, rest) = match input.find(char::is_whitespace) {
            Some(idx) => (&input[..idx], input[idx..].trim_start()),
            None => (input, ""),
        };
        let Some((key, value)) = token.split_once('=') else {
            break;
        };
        if key.eq_ignore_ascii_case("ch") || key.eq_ignore_ascii_case("channel") {
            channel = (!value.is_empty()).then_some(value);
            input = rest;
        } else {
            break;
        }
    }

    ParsedArgs {
        channel,
        remaining: input.trim(),
    }
}
