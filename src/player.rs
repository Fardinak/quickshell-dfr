use crate::framebuffer::{FrameGeometry, DEFAULT_SOCKET_PATH};
use anyhow::{bail, Context, Result};
use std::{
    ffi::OsString,
    io::{self, Read},
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fit {
    Contain,
    Crop,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlayerInput {
    File(PathBuf),
    RawStdin,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlayerOptions {
    pub socket: PathBuf,
    pub input: PlayerInput,
    pub fit: Fit,
    pub looping: bool,
    pub raw_fps: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ParseOutcome {
    Run(PlayerOptions),
    Help,
}

pub fn parse_options<I>(arguments: I, environment_socket: Option<OsString>) -> Result<ParseOutcome>
where
    I: IntoIterator<Item = OsString>,
{
    let mut arguments = arguments.into_iter();
    let mut socket = environment_socket
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET_PATH));
    let mut fit = Fit::Contain;
    let mut looping = false;
    let mut raw = false;
    let mut fps = None;
    let mut input = None;
    let mut options_ended = false;

    while let Some(argument) = arguments.next() {
        if !options_ended {
            match argument.to_str() {
                Some("--") => {
                    options_ended = true;
                    continue;
                }
                Some("--help" | "-h") => return Ok(ParseOutcome::Help),
                Some("--raw") => {
                    raw = true;
                    continue;
                }
                Some("--loop") => {
                    looping = true;
                    continue;
                }
                Some("--socket") => {
                    socket = arguments
                        .next()
                        .map(PathBuf::from)
                        .context("--socket requires a path")?;
                    continue;
                }
                Some("--fit") => {
                    fit = match arguments
                        .next()
                        .context("--fit requires contain or crop")?
                        .to_str()
                    {
                        Some("contain") => Fit::Contain,
                        Some("crop") => Fit::Crop,
                        _ => bail!("--fit must be contain or crop"),
                    };
                    continue;
                }
                Some("--fps") => {
                    fps = Some(
                        arguments
                            .next()
                            .context("--fps requires a number")?
                            .to_str()
                            .context("--fps must be valid UTF-8")?
                            .parse::<f64>()
                            .context("invalid --fps value")?,
                    );
                    continue;
                }
                Some(value) if value.starts_with('-') && value != "-" => {
                    bail!("unknown option {value}")
                }
                _ => {}
            }
        }

        if input.replace(argument).is_some() {
            bail!("exactly one VIDEO argument is required");
        }
    }

    let input = input.context("VIDEO is required")?;
    if let Some(fps) = fps {
        if !fps.is_finite() || fps <= 0.0 {
            bail!("--fps must be greater than zero");
        }
    }
    if raw {
        if input != "-" {
            bail!("--raw input must be - (stdin)");
        }
        if looping {
            bail!("--loop cannot be used with --raw stdin");
        }
        if fps.is_none() {
            bail!("--fps is required with --raw");
        }
    } else {
        if input == "-" {
            bail!("use --raw --fps FPS - for raw stdin input");
        }
        if fps.is_some() {
            bail!("--fps is only valid with --raw");
        }
    }

    Ok(ParseOutcome::Run(PlayerOptions {
        socket,
        input: if raw {
            PlayerInput::RawStdin
        } else {
            PlayerInput::File(PathBuf::from(input))
        },
        fit,
        looping,
        raw_fps: fps,
    }))
}

pub fn video_filter(fit: Fit, width: u32, height: u32) -> String {
    match fit {
        Fit::Contain => format!(
            "scale={width}:{height}:force_original_aspect_ratio=decrease,\
             pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black"
        ),
        Fit::Crop => format!(
            "scale={width}:{height}:force_original_aspect_ratio=increase,\
             crop={width}:{height}"
        ),
    }
}

pub fn ffmpeg_arguments(options: &PlayerOptions, geometry: FrameGeometry) -> Result<Vec<OsString>> {
    let PlayerInput::File(input) = &options.input else {
        bail!("FFmpeg arguments cannot be built for raw stdin");
    };
    let mut arguments: Vec<OsString> = ["-hide_banner", "-loglevel", "error", "-nostdin", "-re"]
        .into_iter()
        .map(OsString::from)
        .collect();
    if options.looping {
        arguments.extend([OsString::from("-stream_loop"), OsString::from("-1")]);
    }
    arguments.push(OsString::from("-i"));
    arguments.push(input.as_os_str().to_owned());
    arguments.extend(
        ["-map", "0:v:0", "-an", "-sn", "-dn", "-vf"]
            .into_iter()
            .map(OsString::from),
    );
    arguments.push(OsString::from(video_filter(
        options.fit,
        geometry.width,
        geometry.height,
    )));
    arguments.extend(
        [
            "-pix_fmt",
            "bgr0",
            "-fps_mode",
            "passthrough",
            "-f",
            "rawvideo",
            "pipe:1",
        ]
        .into_iter()
        .map(OsString::from),
    );
    Ok(arguments)
}

pub fn copy_tight_frame(
    source: &[u8],
    destination: &mut [u8],
    geometry: FrameGeometry,
) -> Result<()> {
    let row_bytes = usize::try_from(geometry.width)?
        .checked_mul(4)
        .ok_or_else(|| anyhow::anyhow!("frame row size overflow"))?;
    let height = usize::try_from(geometry.height)?;
    let source_len = row_bytes
        .checked_mul(height)
        .ok_or_else(|| anyhow::anyhow!("frame size overflow"))?;
    let stride = usize::try_from(geometry.stride)?;
    let declared_minimum = stride
        .checked_mul(height)
        .ok_or_else(|| anyhow::anyhow!("framebuffer size overflow"))?;
    if stride < row_bytes {
        bail!("framebuffer stride is shorter than a pixel row");
    }
    if source.len() != source_len {
        bail!(
            "input frame has {} bytes; expected {source_len}",
            source.len()
        );
    }
    if destination.len() < geometry.buffer_len || geometry.buffer_len < declared_minimum {
        bail!("shared framebuffer is shorter than its declared geometry");
    }

    for row in 0..height {
        let source_start = row * row_bytes;
        let destination_start = row * stride;
        destination[destination_start..destination_start + row_bytes]
            .copy_from_slice(&source[source_start..source_start + row_bytes]);
    }
    Ok(())
}

pub trait FramePresenter {
    fn frame_len(&self) -> usize;
    fn present(&mut self, frame: &[u8]) -> Result<()>;
    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

pub trait FramePacer {
    fn pace(&mut self, frame_number: u64) -> Result<()>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PlaybackReport {
    pub frames: u64,
    pub interrupted: bool,
}

pub fn play_stream<R, O, P>(
    input: &mut R,
    output: &mut O,
    pacer: &mut P,
    interrupted: &AtomicBool,
) -> Result<PlaybackReport>
where
    R: Read,
    O: FramePresenter,
    P: FramePacer,
{
    let frame_len = output.frame_len();
    if frame_len == 0 {
        bail!("frame length must be greater than zero");
    }
    let mut frame = vec![0; frame_len];
    let mut frames = 0;

    loop {
        if interrupted.load(Ordering::Relaxed) {
            output.finish()?;
            return Ok(PlaybackReport {
                frames,
                interrupted: true,
            });
        }

        let mut filled = 0;
        while filled < frame_len {
            match input.read(&mut frame[filled..]) {
                Ok(0) if interrupted.load(Ordering::Relaxed) => {
                    output.finish()?;
                    return Ok(PlaybackReport {
                        frames,
                        interrupted: true,
                    });
                }
                Ok(0) if filled == 0 => {
                    output.finish()?;
                    return Ok(PlaybackReport {
                        frames,
                        interrupted: false,
                    });
                }
                Ok(0) => {
                    bail!("partial input frame at EOF: received {filled} of {frame_len} bytes")
                }
                Ok(read) => filled += read,
                Err(error)
                    if error.kind() == io::ErrorKind::Interrupted
                        && interrupted.load(Ordering::Relaxed) =>
                {
                    output.finish()?;
                    return Ok(PlaybackReport {
                        frames,
                        interrupted: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error).context("failed reading input frame"),
            }
        }

        pacer.pace(frames)?;
        if interrupted.load(Ordering::Relaxed) {
            output.finish()?;
            return Ok(PlaybackReport {
                frames,
                interrupted: true,
            });
        }
        output.present(&frame)?;
        frames += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framebuffer::FrameGeometry;
    use std::{ffi::OsString, io::Cursor, sync::atomic::AtomicBool};

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn contain_filter_preserves_aspect_ratio_and_pads_black() {
        assert_eq!(
            video_filter(Fit::Contain, 2008, 60),
            "scale=2008:60:force_original_aspect_ratio=decrease,pad=2008:60:(ow-iw)/2:(oh-ih)/2:black"
        );
    }

    #[test]
    fn crop_filter_preserves_aspect_ratio_and_fills_the_frame() {
        assert_eq!(
            video_filter(Fit::Crop, 2008, 60),
            "scale=2008:60:force_original_aspect_ratio=increase,crop=2008:60"
        );
    }

    #[test]
    fn tightly_packed_rows_are_copied_without_overwriting_stride_padding() {
        let geometry = FrameGeometry {
            width: 2,
            height: 2,
            stride: 12,
            buffer_len: 24,
        };
        let source: Vec<u8> = (1..=16).collect();
        let mut destination = vec![0xaa; 24];

        copy_tight_frame(&source, &mut destination, geometry).unwrap();

        assert_eq!(
            &destination[..12],
            &[1, 2, 3, 4, 5, 6, 7, 8, 0xaa, 0xaa, 0xaa, 0xaa]
        );
        assert_eq!(
            &destination[12..],
            &[9, 10, 11, 12, 13, 14, 15, 16, 0xaa, 0xaa, 0xaa, 0xaa]
        );
    }

    #[test]
    fn raw_input_requires_an_explicit_frame_rate() {
        let error = parse_options(args(&["--raw", "-"]), None).unwrap_err();
        assert_eq!(error.to_string(), "--fps is required with --raw");
    }

    #[test]
    fn command_line_socket_overrides_environment_and_file_defaults_are_applied() {
        let outcome = parse_options(
            args(&[
                "--socket",
                "/run/custom.sock",
                "--fit",
                "crop",
                "--loop",
                "video.mp4",
            ]),
            Some(OsString::from("/run/environment.sock")),
        )
        .unwrap();

        assert_eq!(
            outcome,
            ParseOutcome::Run(PlayerOptions {
                socket: PathBuf::from("/run/custom.sock"),
                input: PlayerInput::File(PathBuf::from("video.mp4")),
                fit: Fit::Crop,
                looping: true,
                raw_fps: None,
            })
        );
    }

    #[test]
    fn invalid_raw_combinations_are_rejected() {
        for (arguments, expected) in [
            (
                vec!["--raw", "--fps", "60", "input.raw"],
                "--raw input must be - (stdin)",
            ),
            (
                vec!["--raw", "--fps", "60", "--loop", "-"],
                "--loop cannot be used with --raw stdin",
            ),
            (
                vec!["--raw", "--fps", "0", "-"],
                "--fps must be greater than zero",
            ),
        ] {
            assert_eq!(
                parse_options(args(&arguments), None)
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
    }

    #[test]
    fn ffmpeg_arguments_request_realtime_scaled_bgr0_output() {
        let options = PlayerOptions {
            socket: PathBuf::from("/unused"),
            input: PlayerInput::File(PathBuf::from("movie with spaces.mkv")),
            fit: Fit::Crop,
            looping: true,
            raw_fps: None,
        };
        let geometry = FrameGeometry::new(2008, 60).unwrap();

        assert_eq!(
            ffmpeg_arguments(&options, geometry).unwrap(),
            args(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-re",
                "-stream_loop",
                "-1",
                "-i",
                "movie with spaces.mkv",
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-dn",
                "-vf",
                "scale=2008:60:force_original_aspect_ratio=increase,crop=2008:60",
                "-pix_fmt",
                "bgr0",
                "-fps_mode",
                "passthrough",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
        );
    }

    #[test]
    fn playback_paces_and_presents_each_complete_frame() {
        #[derive(Default)]
        struct Presenter {
            frames: Vec<Vec<u8>>,
            finished: bool,
        }
        impl FramePresenter for Presenter {
            fn frame_len(&self) -> usize {
                8
            }
            fn present(&mut self, frame: &[u8]) -> Result<()> {
                self.frames.push(frame.to_vec());
                Ok(())
            }
            fn finish(&mut self) -> Result<()> {
                self.finished = true;
                Ok(())
            }
        }
        #[derive(Default)]
        struct Pacer(Vec<u64>);
        impl FramePacer for Pacer {
            fn pace(&mut self, frame_number: u64) -> Result<()> {
                self.0.push(frame_number);
                Ok(())
            }
        }

        let mut input = Cursor::new((1_u8..=16).collect::<Vec<_>>());
        let mut presenter = Presenter::default();
        let mut pacer = Pacer::default();
        let interrupted = AtomicBool::new(false);

        let report = play_stream(&mut input, &mut presenter, &mut pacer, &interrupted).unwrap();

        assert_eq!(
            report,
            PlaybackReport {
                frames: 2,
                interrupted: false
            }
        );
        assert_eq!(
            presenter.frames,
            vec![(1_u8..=8).collect::<Vec<_>>(), (9_u8..=16).collect()]
        );
        assert!(presenter.finished);
        assert_eq!(pacer.0, vec![0, 1]);
    }

    #[test]
    fn playback_rejects_a_partial_frame_at_eof() {
        struct Presenter;
        impl FramePresenter for Presenter {
            fn frame_len(&self) -> usize {
                8
            }
            fn present(&mut self, _: &[u8]) -> Result<()> {
                Ok(())
            }
        }
        struct Pacer;
        impl FramePacer for Pacer {
            fn pace(&mut self, _: u64) -> Result<()> {
                Ok(())
            }
        }

        let error = play_stream(
            &mut Cursor::new(vec![1_u8; 7]),
            &mut Presenter,
            &mut Pacer,
            &AtomicBool::new(false),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "partial input frame at EOF: received 7 of 8 bytes"
        );
    }
}
