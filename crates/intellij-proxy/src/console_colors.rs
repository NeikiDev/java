//! Readable program output in Zed's debug console.
//!
//! Zed draws the debug console in the theme's muted text color and only
//! changes it for text that carries ANSI colors. The IntelliJ debugger sends
//! the build and program output as DAP `output` events, so all of it ends up
//! gray and hard to read. The relay therefore gives each event a starting
//! ANSI color, which Zed draws like the terminal does:
//!
//! - `stderr` starts red, as in IntelliJ IDEA and VS Code;
//! - every other category starts in the terminal's normal text color;
//! - `telemetry` is left alone (Zed does not show it).
//!
//! Zed parses every event on its own, so the color holds for one event. A
//! reset inside the output (`ESC[0m`, `ESC[m`, as colored loggers write after
//! each colored part) would fall back to the muted color, so the starting
//! color is set again right after it.

const ESC: char = '\u{1b}';

/// The output with its category's starting color, or `None` to leave it as is.
pub fn colorize(output: &str, category: Option<&str>) -> Option<String> {
    let base = match category {
        Some("telemetry") => return None,
        Some("stderr") => "31",
        _ => "39",
    };
    if output.trim().is_empty() {
        return None;
    }
    let mut out = String::with_capacity(output.len() + 16);
    push_color(&mut out, base);
    let mut rest = output;
    while let Some(start) = rest.find(ESC) {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        match sgr_sequence(rest) {
            Some((len, params)) => {
                out.push_str(&rest[..len]);
                if resets_foreground(params) {
                    push_color(&mut out, base);
                }
                rest = &rest[len..];
            }
            None => {
                out.push(ESC);
                rest = &rest[ESC.len_utf8()..];
            }
        }
    }
    out.push_str(rest);
    Some(out)
}

fn push_color(out: &mut String, code: &str) {
    out.push(ESC);
    out.push('[');
    out.push_str(code);
    out.push('m');
}

/// A Select Graphic Rendition sequence (`ESC [ params m`) at the start of
/// `text`: its length in bytes and its parameters.
fn sgr_sequence(text: &str) -> Option<(usize, &str)> {
    let params_start = ESC.len_utf8() + 1;
    if text.as_bytes().get(ESC.len_utf8()) != Some(&b'[') {
        return None;
    }
    let tail = text.get(params_start..)?;
    let params_len = tail
        .bytes()
        .take_while(|byte| byte.is_ascii_digit() || matches!(byte, b';' | b':'))
        .count();
    (tail.as_bytes().get(params_len) == Some(&b'm'))
        .then(|| (params_start + params_len + 1, &tail[..params_len]))
}

/// Whether the text after these SGR parameters has no foreground color, so
/// Zed would draw it muted: the last foreground change is a reset.
fn resets_foreground(params: &str) -> bool {
    let mut reset = false;
    let mut params = params.split(';');
    while let Some(param) = params.next() {
        // Extended colors take their channels as separate parameters
        // (`38;5;n`, `38;2;r;g;b`) unless written with colons (`38:2:r:g:b`).
        // Leading zeros count as in a terminal (`00` resets, `038` is `38`).
        let code = match param.split(':').next().unwrap_or_default() {
            "" => 0,
            code => code.parse::<u16>().unwrap_or(u16::MAX),
        };
        let extended = !param.contains(':') && matches!(code, 38 | 48 | 58);
        match code {
            0 => reset = true,
            30..=39 | 90..=97 => reset = false,
            _ => {}
        }
        if extended {
            let channels = match params.next() {
                Some("5") => 1,
                Some("2") => 3,
                _ => 0,
            };
            for _ in 0..channels {
                params.next();
            }
        }
    }
    reset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_output_gets_the_normal_text_color() {
        assert_eq!(
            colorize("Started App in 1.2 seconds\n", Some("stdout")).as_deref(),
            Some("\x1b[39mStarted App in 1.2 seconds\n")
        );
        assert_eq!(
            colorize("[INFO] BUILD SUCCESS\n", Some("console")).as_deref(),
            Some("\x1b[39m[INFO] BUILD SUCCESS\n")
        );
        assert_eq!(
            colorize("Connected\n", None).as_deref(),
            Some("\x1b[39mConnected\n")
        );
    }

    #[test]
    fn stderr_is_red() {
        assert_eq!(
            colorize("Exception in thread \"main\"\n", Some("stderr")).as_deref(),
            Some("\x1b[31mException in thread \"main\"\n")
        );
    }

    #[test]
    fn telemetry_and_blank_output_are_untouched() {
        assert_eq!(colorize("{}", Some("telemetry")), None);
        assert_eq!(colorize("\n", Some("stdout")), None);
        assert_eq!(colorize("", Some("stdout")), None);
    }

    #[test]
    fn resets_return_to_the_starting_color() {
        assert_eq!(
            colorize("\x1b[32mINFO\x1b[0m done", Some("stdout")).as_deref(),
            Some("\x1b[39m\x1b[32mINFO\x1b[0m\x1b[39m done")
        );
        assert_eq!(
            colorize("a\x1b[00mb", Some("stdout")).as_deref(),
            Some("\x1b[39ma\x1b[00m\x1b[39mb")
        );
        assert_eq!(
            colorize("\x1b[1mbold\x1b[m tail", Some("stderr")).as_deref(),
            Some("\x1b[31m\x1b[1mbold\x1b[m\x1b[31m tail")
        );
    }

    #[test]
    fn a_reset_followed_by_a_color_is_kept() {
        // Spring Boot writes `ESC[0;39m` after each colored part.
        for sequence in [
            "\x1b[0;39m",
            "\x1b[0;32m",
            "\x1b[0;38;5;10m",
            "\x1b[0;38:2:0:0:0m",
        ] {
            let output = format!("a{sequence}b");
            assert_eq!(
                colorize(&output, Some("stdout")),
                Some(format!("\x1b[39m{output}"))
            );
        }
    }

    #[test]
    fn color_channels_are_not_read_as_resets() {
        // The zeros in `38;2;0;0;0` and `48;5;0` are channels, not resets.
        let output = "\x1b[38;2;0;0;0mblack\x1b[48;5;0mon black";
        assert_eq!(
            colorize(output, Some("stdout")),
            Some(format!("\x1b[39m{output}"))
        );
        // A reset after a background color still resets the foreground.
        assert_eq!(
            colorize("\x1b[48;5;0;0mx", Some("stdout")).as_deref(),
            Some("\x1b[39m\x1b[48;5;0;0m\x1b[39mx")
        );
    }

    #[test]
    fn other_escape_sequences_pass_through() {
        let output = "50%\x1b[2K\x1b[1G100% \x1b";
        assert_eq!(
            colorize(output, Some("stdout")),
            Some(format!("\x1b[39m{output}"))
        );
    }

    #[test]
    fn multibyte_text_is_kept() {
        assert_eq!(
            colorize("Größe: 5 ✓\x1b[0mü", Some("stdout")).as_deref(),
            Some("\x1b[39mGröße: 5 ✓\x1b[0m\x1b[39mü")
        );
    }
}
