//! Opens the window, with the renderer that works.
//!
//! OpenGL takes about a third of the memory that wgpu does, which loads
//! Vulkan, Direct3D and OpenGL all together. wgpu is for where there is no
//! usable OpenGL, as over some Remote Desktop connections.

use crate::log_warn;
use eframe::{App, CreationContext, NativeOptions, Renderer, egui::ViewportBuilder};
use std::cell::Cell;

const RENDERERS: [Renderer; 2] = [Renderer::Glow, Renderer::Wgpu];

/// Runs the app made by `make` in a window until that is closed.
pub fn run(name: &str, window: ViewportBuilder, make: impl FnOnce(&CreationContext) -> Box<dyn App>) -> eframe::Result {
    run_with(&RENDERERS, &|_| {}, name, window, make)
}

/// Like [`run`], with the first of `renderers` that starts. `adjust` may
/// change the options of each try.
///
/// eframe can run again in the same process, on the same event loop, after a
/// start that failed ([`NativeOptions::run_and_return`]). Not after a panic,
/// which leaves winit's event loop unusable: eframe panics, rather than fails,
/// if an OpenGL driver is there but has no 24-bit colour format at all.
pub fn run_with(
    renderers: &[Renderer],
    adjust: &dyn Fn(&mut NativeOptions),
    name: &str,
    window: ViewportBuilder,
    make: impl FnOnce(&CreationContext) -> Box<dyn App>,
) -> eframe::Result {
    first_that_starts(renderers, make, |renderer, make| {
        let mut options = NativeOptions { viewport: window.clone(), renderer, run_and_return: true, ..Default::default() };
        adjust(&mut options);
        // eframe calls this once it has a window that it can draw in.
        let create = |cc: &CreationContext<'_>| {
            let make = make.take().ok_or("the app was made before")?;
            crate::ui::frame::remove_outline(cc);
            Ok(make(cc))
        };
        eframe::run_native(name, options, Box::new(create))
    })
}

/// Calls `start` with each renderer until one works. Once it took `make` out,
/// an error is the app's end and no reason to start again: `make` is there
/// only once.
fn first_that_starts<R: Copy + std::fmt::Debug, M, E: std::fmt::Display>(
    renderers: &[R],
    make: M,
    mut start: impl FnMut(R, &Cell<Option<M>>) -> Result<(), E>,
) -> Result<(), E> {
    let make = Cell::new(Some(make));
    let (last, others) = renderers.split_last().expect("a renderer");
    for renderer in others {
        let result = start(*renderer, &make);
        let unused = make.take();
        let (Err(e), Some(unused)) = (&result, unused) else { return result };
        log_warn!("the window cannot be drawn with {renderer:?}, trying the next way: {e}");
        make.set(Some(unused));
    }
    start(*last, &make)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Starts with "a", "b" and "c", of which `works` can make the app, which
    /// ends with `end`. Returns what was tried, how many apps were made, and
    /// the result.
    fn play(works: &str, end: Result<(), String>) -> (String, u32, Result<(), String>) {
        let (mut tried, made) = (String::new(), Cell::new(0));
        let make = || made.set(made.get() + 1);
        let result = first_that_starts(&["a", "b", "c"], make, |r, make| {
            tried += r;
            if r != works {
                return Err(format!("no {r}"));
            }
            make.take().expect("still there")();
            end.clone()
        });
        (tried, made.get(), result)
    }

    #[test]
    fn the_first_that_starts_runs_the_app() {
        assert_eq!(play("a", Ok(())), ("a".into(), 1, Ok(())));
        assert_eq!(play("b", Ok(())), ("ab".into(), 1, Ok(())));
        assert_eq!(play("c", Ok(())), ("abc".into(), 1, Ok(())));
        assert_eq!(play("", Ok(())), ("abc".into(), 0, Err("no c".into())));
    }

    /// The app has the engine: there must never be two.
    #[test]
    fn an_app_that_ran_is_not_started_again() {
        for works in ["a", "b", "c"] {
            let (tried, made, result) = play(works, Err("lost".into()));
            assert_eq!((made, result), (1, Err("lost".into())), "{works}");
            assert!(tried.ends_with(works));
        }
    }
}
