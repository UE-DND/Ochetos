use std::path::{Path, PathBuf};

/// A source file and line/column reference extracted from a compiler, linker, or `CMake` log line.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BuildDiagnosticLocation {
    pub path: String,
    pub line: usize,
    pub column: Option<usize>,
}

impl BuildDiagnosticLocation {
    const LINKER_MARKERS: [&'static str; 4] = [
        "undefined reference",
        "multiple definition",
        "error:",
        "warning:",
    ];

    const DIAGNOSTIC_PREFIXES: [&'static str; 6] = [
        "error:",
        "fatal error:",
        "warning:",
        "note:",
        "undefined reference",
        "multiple definition",
    ];

    /// Parses a source location from a build log line emitted by GCC, Clang, GNU ld, or `CMake`.
    #[must_use]
    pub fn parse(log_line: &str) -> Option<Self> {
        Self::parse_with_message(log_line).map(|(location, _)| location)
    }

    /// Returns the location and its original message without reparsing the path.
    /// For `CMake` headers and include chains, retains the full descriptive line.
    #[must_use]
    pub fn parse_with_message(log_line: &str) -> Option<(Self, &str)> {
        let line = log_line.trim();
        // MSBuild prefixes parallel project output with a numeric node id.
        let line = match line.split_once('>') {
            Some((node, rest)) if !node.is_empty() && node.bytes().all(|b| b.is_ascii_digit()) => {
                rest.trim_start()
            }
            _ => line,
        };
        if let Some(loc) = Self::parse_cmake(line) {
            return Some((loc, line));
        }
        if let Some(rest) = line
            .strip_prefix("In file included from ")
            .or_else(|| line.strip_prefix("from "))
        {
            return Self::extract_path_line_column(rest, false).map(|(loc, _)| (loc, line));
        }
        if let Some(quoted) = line.strip_prefix('"')
            && let Some((path, suffix)) = quoted.split_once("\", line ")
            && let Some((row, message)) = suffix.split_once(':')
            && Self::is_plausible_path(path)
            && Self::is_diagnostic_tail(&suffix[row.len()..])
        {
            // Arm Compiler reports a quoted path and a line without a column.
            let line = row.parse::<usize>().ok().filter(|&n| n > 0)?;
            return Some((
                Self {
                    path: path.to_owned(),
                    line,
                    column: None,
                },
                message.trim_start(),
            ));
        }
        let source = Self::strip_linker_prefix(line);
        Self::extract_path_line_column(source, true).or_else(|| Self::parse_msvc(source))
    }

    /// Joins relative source paths to the project root without touching the filesystem.
    #[must_use]
    pub fn resolve_path(&self, project_root: Option<&Path>) -> Option<PathBuf> {
        let parsed = Path::new(&self.path);
        if parsed.is_absolute() || Self::has_windows_drive_prefix(&self.path) {
            Some(parsed.to_path_buf())
        } else {
            Some(project_root?.join(parsed))
        }
    }

    fn parse_cmake(line: &str) -> Option<Self> {
        [
            "CMake Error at ",
            "CMake Warning at ",
            "CMake Warning (dev) at ",
            "CMake Error (dev) at ",
            "CMake Deprecation Error at ",
            "CMake Deprecation Warning at ",
        ]
        .into_iter()
        .find_map(|p| line.strip_prefix(p).and_then(Self::extract_path_and_line))
    }

    fn strip_linker_prefix(mut line: &str) -> &str {
        // Remove only recognized tool and object labels. Drive colons and spaces
        // in the actual source path must survive on both platforms.
        loop {
            let start = if Self::has_windows_drive_prefix(line) {
                2
            } else {
                0
            };
            let Some(offset) = line[start..].find(':') else {
                break;
            };
            let (prefix, rest) = line.split_at(start + offset);
            let rest = &rest[1..];
            let name = prefix.rsplit(['/', '\\']).next().unwrap_or(prefix);
            let tool = name.trim_suffix(".exe");
            if !matches!(tool, "ld" | "ld.bfd" | "ld.lld")
                && !tool.ends_with("-ld")
                && !tool.ends_with("-ld.bfd")
                && !tool.ends_with("-ld.lld")
                && !Path::new(name.trim_suffix(')'))
                    .extension()
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("o") || ext.eq_ignore_ascii_case("obj")
                    })
            {
                break;
            }
            // A bare object may itself be the diagnostic location.
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                break;
            }
            line = rest.trim_start();
        }
        line
    }

    fn parse_msvc(text: &str) -> Option<(Self, &str)> {
        let (head, tail) = text.split_once("):").or_else(|| text.split_once(") :"))?;
        let (path, coords) = head.rsplit_once('(')?;
        let path = path.trim_end();
        if !Self::is_plausible_path(path) {
            return None;
        }
        let (line, column) = match coords.split_once(',') {
            Some((row, col)) => (
                row,
                Some(col.trim().parse::<usize>().ok()?).filter(|&n| n > 0),
            ),
            None => (coords, None),
        };
        let line = line.trim().parse::<usize>().ok()?;
        let message = tail.trim_start();
        let category = message.split_once(':')?.0;
        let mut words = category.split_ascii_whitespace();
        let mut severity = words.next()?;
        if severity.eq_ignore_ascii_case("fatal") {
            severity = words.next()?;
        }
        if line == 0
            || !["warning", "error", "note"]
                .iter()
                .any(|s| severity.eq_ignore_ascii_case(s))
        {
            return None;
        }
        Some((
            Self {
                path: path.to_owned(),
                line,
                column,
            },
            message,
        ))
    }

    fn extract_path_and_line(substring: &str) -> Option<Self> {
        let head = substring.trim_suffix(':');
        let head = if head.ends_with(')') {
            head.rsplit_once(" (")?.0
        } else {
            head
        };
        let colon = head.rfind(':')?;
        let raw_path = head[..colon].trim();
        let raw_line = &head[colon + 1..];
        let line: usize = raw_line.parse().ok()?;
        if !Self::is_plausible_path(raw_path) || line == 0 {
            return None;
        }
        Some(Self {
            path: raw_path.to_string(),
            line,
            column: None,
        })
    }

    fn extract_path_line_column(
        substring: &str,
        require_diagnostic_tail: bool,
    ) -> Option<(Self, &str)> {
        // Skip Windows drive colon (e.g. `C:\...`) when scanning for `:line`.
        let mut search_start = if Self::has_windows_drive_prefix(substring.trim_start()) {
            let leading = substring.len() - substring.trim_start().len();
            leading + 2
        } else {
            0
        };

        while let Some(rel_colon) = substring[search_start..].find(':') {
            let colon = search_start + rel_colon;
            let after_colon = colon + 1;
            let line_digits_end = Self::digits_end(substring, after_colon);
            if line_digits_end > after_colon {
                let raw_path = substring[..colon].trim();

                let mut column = None;
                let mut tail_start = line_digits_end;
                if substring[tail_start..].starts_with(':') {
                    let after_second = tail_start + 1;
                    let col_digits_end = Self::digits_end(substring, after_second);
                    if col_digits_end > after_second
                        && Self::is_column_terminator(
                            &substring[col_digits_end..],
                            require_diagnostic_tail,
                        )
                        && let Ok(col) = substring[after_second..col_digits_end].parse::<usize>()
                    {
                        // A zero column denotes a line-only diagnostic.
                        column = (col > 0).then_some(col);
                        tail_start = col_digits_end;
                    }
                }

                let tail = &substring[tail_start..];
                let valid_tail = if require_diagnostic_tail {
                    Self::is_diagnostic_tail(tail)
                } else {
                    tail.is_empty() || tail.starts_with(':') || tail.starts_with(',')
                };
                if valid_tail && Self::is_plausible_path(raw_path) {
                    // A bad row must not turn the column into a row and become part of the path.
                    let line = substring[after_colon..line_digits_end]
                        .parse::<usize>()
                        .ok()
                        .filter(|&n| n > 0)?;
                    return Some((
                        Self {
                            path: raw_path.to_string(),
                            line,
                            column,
                        },
                        tail.trim_prefix(':').trim_start(),
                    ));
                }
            }
            search_start = after_colon;
        }
        None
    }

    fn digits_end(text: &str, start: usize) -> usize {
        start
            + text.as_bytes()[start..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count()
    }

    fn is_column_terminator(tail: &str, require_diagnostic_tail: bool) -> bool {
        tail.starts_with(':')
            || (!require_diagnostic_tail && (tail.is_empty() || tail.starts_with(',')))
    }

    fn is_diagnostic_tail(tail: &str) -> bool {
        let Some(after_colon) = tail.strip_prefix(':') else {
            return false;
        };
        if after_colon.starts_with('(') {
            let lower = after_colon.to_ascii_lowercase();
            return Self::LINKER_MARKERS.iter().any(|m| lower.contains(m));
        }
        let message = after_colon.trim_start();
        Self::DIAGNOSTIC_PREFIXES.iter().any(|p| {
            message
                .get(..p.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(p))
        })
    }

    const fn has_windows_drive_prefix(path: &str) -> bool {
        let bytes = path.as_bytes();
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\')
    }

    fn is_plausible_path(path: &str) -> bool {
        if path.is_empty()
            || path.contains("://")
            || path.starts_with('[')
            || path.contains(['\0', '\n', '\r'])
        {
            return false;
        }
        let Some(last) = path.rsplit(['/', '\\']).next() else {
            return false;
        };
        if last.is_empty() {
            return false;
        }
        path.contains('/') || path.contains('\\') || last.contains('.')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gcc_clang_ld_and_cmake_diagnostics() {
        assert_eq!(
            BuildDiagnosticLocation::parse("Core/Src/main.c:42:13: error: 'x' undeclared"),
            Some(BuildDiagnosticLocation {
                path: "Core/Src/main.c".into(),
                line: 42,
                column: Some(13),
            })
        );
        assert_eq!(
            BuildDiagnosticLocation::parse(
                "/tmp/proj/Core/Src/main.c:54:(.text.main+0x12): undefined reference to `foo'"
            ),
            Some(BuildDiagnosticLocation {
                path: "/tmp/proj/Core/Src/main.c".into(),
                line: 54,
                column: None,
            })
        );
        assert_eq!(
            BuildDiagnosticLocation::parse(
                "Core/Src/main.c:54: undefined reference to `HAL_GPIO_TogglePin'"
            ),
            Some(BuildDiagnosticLocation {
                path: "Core/Src/main.c".into(),
                line: 54,
                column: None,
            })
        );
        assert_eq!(
            BuildDiagnosticLocation::parse("CMake Error at CMakeLists.txt:15 (add_executable):"),
            Some(BuildDiagnosticLocation {
                path: "CMakeLists.txt".into(),
                line: 15,
                column: None,
            })
        );
        assert_eq!(
            BuildDiagnosticLocation::parse("In file included from Core/Inc/main.h:12,"),
            Some(BuildDiagnosticLocation {
                path: "Core/Inc/main.h".into(),
                line: 12,
                column: None,
            })
        );
    }

    #[test]
    fn parses_windows_drive_paths_without_splitting_drive_colon() {
        let parsed = BuildDiagnosticLocation::parse(
            r"C:\Users\dev\STM32\Core\Src\main.c:105:9: warning: unused variable",
        )
        .expect("should parse Windows drive diagnostic");
        assert_eq!(parsed.path, r"C:\Users\dev\STM32\Core\Src\main.c");
        assert_eq!(parsed.line, 105);
        assert_eq!(parsed.column, Some(9));

        let cmake = BuildDiagnosticLocation::parse(
            r"CMake Warning at D:\Workspace\cmake\toolchain.cmake:8:",
        )
        .expect("should parse Windows CMake path");
        assert_eq!(cmake.path, r"D:\Workspace\cmake\toolchain.cmake");
        assert_eq!(cmake.line, 8);
    }

    #[test]
    fn cmake_preserves_parenthesized_paths_and_compiler_zero_columns_are_line_only() {
        let loc = BuildDiagnosticLocation::parse(
            "CMake Warning (dev) at Board (Rev A)/CMakeLists.txt:7 (project):",
        )
        .unwrap();
        assert_eq!(loc.path, "Board (Rev A)/CMakeLists.txt");
        assert_eq!(loc.line, 7);
        assert_eq!(
            loc.resolve_path(Some(Path::new("root"))),
            Some(Path::new("root").join("Board (Rev A)/CMakeLists.txt"))
        );
        let gcc = BuildDiagnosticLocation::parse("main.c:15:0: warning: ignored").unwrap();
        assert_eq!(
            (gcc.path.as_str(), gcc.line, gcc.column),
            ("main.c", 15, None)
        );
    }

    #[test]
    fn linker_and_windows_tool_prefixes_leave_a_resolvable_location() {
        for (input, expected, column, message) in [
            (
                r"C:\Program Files\bin\arm-none-eabi-ld.exe: build/foo.c.obj: D:\My App\main.c:42: undefined reference to foo",
                r"D:\My App\main.c",
                None,
                "undefined reference to foo",
            ),
            (
                "/opt/arm-none-eabi-ld: libhal.a(gpio.o): Core/Src/main.c:42: multiple definition of foo",
                "Core/Src/main.c",
                None,
                "multiple definition of foo",
            ),
            (
                r"D:\Board (A)\main.c(42,5): error C2065: 'i'",
                r"D:\Board (A)\main.c",
                Some(5),
                "error C2065: 'i'",
            ),
            (
                r"src\main.c(42) : warning C4101: unused",
                r"src\main.c",
                None,
                "warning C4101: unused",
            ),
        ] {
            let (loc, actual) = BuildDiagnosticLocation::parse_with_message(input).unwrap();
            assert_eq!(
                (loc.path.as_str(), loc.line, loc.column),
                (expected, 42, column)
            );
            assert_eq!(actual, message);
        }
        for invalid in [
            "main.c(0): error C1: bad",
            "main.c(3): task: building",
            "main.c(1,b): error: bad",
        ] {
            assert_eq!(BuildDiagnosticLocation::parse(invalid), None);
        }
    }

    #[test]
    fn numbers_inside_directory_names_do_not_hide_the_source_location() {
        for path in [
            "src/board:0/main.c",
            "src/board:18446744073709551616/main.c",
        ] {
            let loc = BuildDiagnosticLocation::parse(&format!("{path}:12: error: x")).unwrap();
            assert_eq!((loc.path.as_str(), loc.line, loc.column), (path, 12, None));
        }
    }

    #[test]
    fn compiler_and_linker_wrappers_keep_the_real_source_path_and_message() {
        for (line, message) in [
            (
                r"12> C:\Build\main.c( 42, 0 ): warning C4005: redefined",
                "warning C4005: redefined",
            ),
            (
                r"arm-none-eabi-ld: lib.a(board.o):C:\Build\main.c:42: undefined reference to x",
                "undefined reference to x",
            ),
            (
                r#""C:\Build\main.c", line 42: Error: #20: undefined"#,
                "Error: #20: undefined",
            ),
        ] {
            let (loc, msg) = BuildDiagnosticLocation::parse_with_message(line).unwrap();
            assert_eq!(
                (loc.path.as_str(), loc.line, loc.column, msg),
                (r"C:\Build\main.c", 42, None, message)
            );
        }
        for invalid in [
            "src.c:0:5: error: bad",
            "src.c:18446744073709551616:5: warning: bad",
            "a.c\0:3: error: bad",
        ] {
            assert_eq!(BuildDiagnosticLocation::parse(invalid), None);
        }
    }

    #[test]
    fn rejects_urls_and_progress_prefixes() {
        assert_eq!(
            BuildDiagnosticLocation::parse("https://example.com:443: error: bad"),
            None
        );
        assert_eq!(
            BuildDiagnosticLocation::parse("12:34:56 warning: not a file"),
            None
        );
        assert_eq!(
            BuildDiagnosticLocation::parse("collect2: error: ld returned 1 exit status"),
            None
        );
        assert_eq!(
            BuildDiagnosticLocation::parse("[50%] Building C object main.c.obj"),
            None
        );
    }
}
