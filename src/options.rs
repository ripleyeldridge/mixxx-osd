use std::{ffi::OsString, path::PathBuf};

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Options {
    pub help: bool,
    pub gui: bool,
    pub video: Option<PathBuf>,
    pub screen: Option<String>,
    pub windowed: bool,
}

impl Options {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, String> {
        let mut options = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("--help" | "-h") => options.help = true,
                Some("--gui") => options.gui = true,
                Some("--video") => {
                    options.video = Some(PathBuf::from(args.next().ok_or("--video needs a path")?));
                }
                Some("--screen") => {
                    options.screen = Some(
                        args.next()
                            .ok_or("--screen needs an exact monitor name")?
                            .into_string()
                            .map_err(|_| "monitor name must be UTF-8")?,
                    );
                }
                Some("--windowed") => options.windowed = true,
                _ => return Err("unsupported arguments; use --help".into()),
            }
        }
        if !options.help {
            if !options.gui
                && (options.video.is_some() || options.screen.is_some() || options.windowed)
            {
                return Err("--video, --screen and --windowed require --gui".into());
            }
            if options.windowed && options.screen.is_some() {
                return Err("--screen and --windowed cannot be combined".into());
            }
        }
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, String> {
        Options::parse(args.iter().map(OsString::from))
    }

    #[test]
    fn receiver_remains_the_default() {
        assert_eq!(parse(&[]).unwrap(), Options::default());
    }

    #[test]
    fn explicit_graphical_output_options() {
        let options =
            parse(&["--gui", "--video", "/tmp/clip.mp4", "--screen", "HDMI-A-1"]).unwrap();
        assert_eq!(options.video, Some("/tmp/clip.mp4".into()));
        assert_eq!(options.screen.as_deref(), Some("HDMI-A-1"));
        assert!(parse(&["--gui", "--windowed"]).unwrap().windowed);
    }

    #[test]
    fn rejects_incomplete_or_conflicting_options() {
        for args in [
            vec!["--video"],
            vec!["--gui", "--screen"],
            vec!["--windowed"],
            vec!["--gui", "--windowed", "--screen", "HDMI-A-1"],
        ] {
            assert!(parse(&args).is_err());
        }
    }
}
