// Copyright © 2026 Michael Shields
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

mod args;
mod color;
mod completions;
mod env;
mod error;
mod git;
mod graph;
mod oid;
mod out;
mod pager;
mod render;
mod signal;

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::Write;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

const BUILD_VERSION: &str = match option_env!("GHIST_BUILD_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

const _: () = assert!(
    !BUILD_VERSION.is_empty(),
    "GHIST_BUILD_VERSION is set but empty; unset it or set it to a version"
);

#[derive(Debug, Default)]
pub struct Context {
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    pub stdout_is_terminal: bool,
    pub terminal_columns: Option<usize>,
    pub signal: Arc<AtomicUsize>,
}

impl Context {
    #[must_use]
    pub fn writer<'a>(&'a self, fd: BorrowedFd<'a>) -> impl Write + 'a {
        signal::Writer::new(fd, &self.signal)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Exit {
    Code(u8),
    Signal(i32),
}

#[must_use]
pub fn run(ctx: &Context, out: &mut dyn Write, err: &mut dyn Write) -> Exit {
    let result = execute(ctx, out, err);
    if let Ok(signal @ 1..) = i32::try_from(ctx.signal.load(Ordering::Relaxed)) {
        return Exit::Signal(signal);
    }
    let exit = match result {
        Ok(()) => Exit::Code(0),
        Err(error) => match error.report(err) {
            Ok(()) if error.is_broken_pipe() => Exit::Code(0),
            Ok(()) => error.exit(),
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Exit::Code(0),
            Err(_) => Exit::Code(1),
        },
    };
    if let Ok(signal @ 1..) = i32::try_from(ctx.signal.load(Ordering::Relaxed)) {
        Exit::Signal(signal)
    } else {
        exit
    }
}

fn execute(ctx: &Context, out: &mut dyn Write, err: &mut dyn Write) -> Result<(), error::Error> {
    match args::parse(&ctx.args)? {
        args::Action::Help => out.write_all(args::HELP.as_bytes())?,
        args::Action::Version => out.write_all(format!("{BUILD_VERSION}\n").as_bytes())?,
        args::Action::Log(args) => return log(ctx, &args, out, err),
        args::Action::Completions(shell) => out.write_all(shell.script().as_bytes())?,
    }
    out.flush()?;
    Ok(())
}

fn log(
    ctx: &Context,
    args: &args::LogArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), error::Error> {
    let (config, mut stderr) = git::config::Config::read(ctx)?;
    let result = (|| {
        let mailmap = config.boolean(b"log.mailmap", true)?;
        color::validate(&config)?;
        let pager = pager::resolve(ctx, &config)?;
        let color = color::want_color(ctx, &config, pager.is_some())?;
        let palette = if color {
            Some(color::Palette::read(&config)?)
        } else {
            None
        };
        let stat_options = render::stat::Options::read(ctx, &config)?;
        let mut sizes = git::catfile::Sizes::new(ctx);
        let mut lookup_failed = false;
        let hidden = git::revs::hidden(ctx, args)?;
        let output = RefCell::new(out::Output::new(ctx, out, pager));
        let mut writer = out::Shared(&output);
        let mut renderer = render::Renderer::new(&mut writer, palette.as_ref(), hidden);
        let mut flush = || output.borrow_mut().flush();
        let walked = git::log::walk(
            ctx,
            args,
            mailmap,
            color,
            &mut flush,
            &mut |record, reader| {
                renderer.commit(&record)?;
                if args.stat {
                    let mut flush_sizes = || output.borrow_mut().flush();
                    let files = git::stat::read(reader, &mut |hash| {
                        let size = sizes.get(hash, &mut flush_sizes);
                        lookup_failed |= size.is_err();
                        size
                    })?;
                    renderer.stat(&files, stat_options, args.patch)?;
                }
                if args.patch {
                    let mut first = !args.stat;
                    while let Some(line) = reader.diff_line()? {
                        renderer.patch_line(line, first)?;
                        first = false;
                    }
                }
                Ok(())
            },
        );
        let size_result = sizes.finish(output.borrow().has_failed());
        let finished = output.borrow_mut().finish();
        let (warnings, walked) = match walked {
            Ok(warnings) => (warnings, Ok(())),
            Err(error::Error::WithStderr {
                error,
                stderr: warnings,
            }) => (warnings, Err(*error)),
            Err(error) => (Vec::new(), Err(error)),
        };
        match size_result {
            Ok(size_warnings) => stderr.extend(size_warnings),
            Err(error) if matches!(walked, Err(error::Error::Git { .. })) => {
                error.report(&mut stderr)?;
            }
            Err(error) => {
                stderr.extend(warnings);
                if let Err(other) = walked
                    && !lookup_failed
                {
                    other.report(&mut stderr)?;
                }
                return Err(error);
            }
        }
        stderr.extend(warnings);
        if let Err(error) = walked {
            if error.is_broken_pipe() {
                finished?;
            }
            return Err(error);
        }
        finished
    })();
    match result {
        Ok(()) => {
            err.write_all(&stderr)?;
            err.flush()?;
            Ok(())
        }
        Err(error) => Err(error::Error::with_stderr(error, stderr)),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    struct FailAfter {
        left: usize,
        fail_flush: bool,
    }

    impl Write for FailAfter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.left == 0 {
                return Err(io::Error::other("write failed"));
            }
            let count = self.left.min(bytes.len());
            self.left -= count;
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::other("flush failed"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn broken_stdout_and_stderr_are_quiet_successes() {
        struct BrokenPipe;
        impl Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        let ctx = Context {
            args: vec!["--help".into()],
            ..Context::default()
        };
        let mut err = Vec::new();
        assert_eq!(run(&ctx, &mut BrokenPipe, &mut err), Exit::Code(0));
        assert_eq!(err, b"");
        let ctx = Context {
            args: vec!["--bad".into()],
            ..Context::default()
        };
        assert_eq!(run(&ctx, &mut Vec::new(), &mut BrokenPipe), Exit::Code(0));
        assert_eq!(
            BrokenPipe.flush().unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn build_version_is_the_variable_or_the_crate_version() {
        assert_eq!(
            BUILD_VERSION,
            option_env!("GHIST_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn informational_output() {
        for (args, expected) in [
            (vec!["--help"], args::HELP),
            (vec!["--version"], &format!("{BUILD_VERSION}\n")),
            (
                vec!["--completions", "bash"],
                completions::Shell::Bash.script(),
            ),
            (
                vec!["--completions", "zsh"],
                completions::Shell::Zsh.script(),
            ),
        ] {
            let ctx = Context {
                args: args.into_iter().map(OsString::from).collect(),
                ..Context::default()
            };
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(run(&ctx, &mut out, &mut err), Exit::Code(0));
            assert_eq!(out, expected.as_bytes());
            assert_eq!(err, b"");
        }
    }

    #[test]
    fn usage_error_goes_to_stderr() {
        let ctx = Context {
            args: vec!["--bad".into()],
            ..Context::default()
        };
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(run(&ctx, &mut out, &mut err), Exit::Code(2));
        assert_eq!(out, b"");
        assert_eq!(err, b"ghist: unknown option: --bad; see ghist --help\n");
    }

    #[test]
    fn handles_each_partial_stdout_write() {
        for (args, size) in [
            (vec!["--help"], args::HELP.len()),
            (vec!["--version"], BUILD_VERSION.len() + 1),
            (
                vec!["--completions", "bash"],
                completions::Shell::Bash.script().len(),
            ),
            (
                vec!["--completions", "zsh"],
                completions::Shell::Zsh.script().len(),
            ),
        ] {
            let ctx = Context {
                args: args.into_iter().map(OsString::from).collect(),
                ..Context::default()
            };
            for left in 0..size {
                let mut err = Vec::new();
                assert_eq!(
                    run(
                        &ctx,
                        &mut FailAfter {
                            left,
                            fail_flush: false
                        },
                        &mut err
                    ),
                    Exit::Code(1)
                );
                assert_eq!(err, b"ghist: write failed\n");
            }
        }
    }

    #[test]
    fn handles_stderr_write_and_flush_failure() {
        let ctx = Context {
            args: vec!["--bad".into()],
            ..Context::default()
        };
        let size = b"ghist: unknown option: --bad; see ghist --help\n".len();
        for left in 0..size {
            assert_eq!(
                run(
                    &ctx,
                    &mut Vec::new(),
                    &mut FailAfter {
                        left,
                        fail_flush: false
                    }
                ),
                Exit::Code(1)
            );
        }
        assert_eq!(
            run(
                &ctx,
                &mut Vec::new(),
                &mut FailAfter {
                    left: size,
                    fail_flush: true
                }
            ),
            Exit::Code(1)
        );
        assert_eq!(
            run(
                &ctx,
                &mut Vec::new(),
                &mut FailAfter {
                    left: size,
                    fail_flush: false
                }
            ),
            Exit::Code(2)
        );
    }

    #[test]
    fn handles_stdout_flush_failure() {
        let mut err = Vec::new();
        assert_eq!(
            run(
                &Context {
                    args: vec!["--help".into()],
                    ..Context::default()
                },
                &mut FailAfter {
                    left: usize::MAX,
                    fail_flush: true
                },
                &mut err
            ),
            Exit::Code(1)
        );
        assert_eq!(err, b"ghist: flush failed\n");
    }
}
