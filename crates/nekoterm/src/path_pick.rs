//! The system file or folder picker behind a "Browse..." button: a path is chosen, never typed.

use gpui::{Context, PathPromptOptions};
use std::path::PathBuf;

/// What to say when the picker cannot be used.
pub fn picker_problem(detail: Option<&str>) -> String {
    match detail {
        Some(e) => format!("The system file picker is not available ({e})."),
        None => "The file picker closed unexpectedly.".to_string(),
    }
}

/// Open the picker. `on_pick` gets the chosen path; `on_problem` a sentence when the picker could
/// not be shown. Closing the picker without a choice does neither.
pub fn browse_path<V: 'static>(
    cx: &mut Context<V>,
    files: bool,
    directories: bool,
    prompt: &str,
    on_pick: impl FnOnce(&mut V, PathBuf, &mut Context<V>) + 'static,
    on_problem: impl FnOnce(&mut V, String, &mut Context<V>) + 'static,
) {
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files,
        directories,
        multiple: false,
        prompt: Some(prompt.to_string().into()),
    });
    cx.spawn(async move |this, cx| {
        let problem = match rx.await {
            Ok(Ok(Some(paths))) => match paths.into_iter().next() {
                Some(p) => {
                    let _ = this.update(cx, |v, cx| on_pick(v, p, cx));
                    return;
                }
                None => return,
            },
            Ok(Ok(None)) => return,
            Ok(Err(e)) => picker_problem(Some(&e.to_string())),
            Err(_) => picker_problem(None),
        };
        let _ = this.update(cx, |v, cx| on_problem(v, problem, cx));
    })
    .detach();
}
