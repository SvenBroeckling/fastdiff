//! The vim command line (`:`): parsing the commands a diff viewer can use. fastdiff edits
//! nothing, so the write commands do nothing and `:wq` / `:x` close like `:q`.

use gpui::Action;

use super::actions::*;

/// A line to go to: `:42`, `:$`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    /// 1-based, as typed.
    Number(u32),
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabStep {
    Next,
    Prev,
    First,
    Last,
}

pub enum Command {
    /// `:w`, `:wa`, `:up`: nothing to write.
    Nothing,
    /// `:q`, `:wq`, `:x`, `:close`, `:tabclose`
    CloseTab,
    /// `:qa`, `:wqa`, `:xa`
    Quit,
    Line(Line),
    Tab(TabStep),
    NoHighlight,
    /// `:set wrap` (Some(true)), `:set nowrap`, `:set wrap!` / `invwrap` (None: toggle).
    Wrap(Option<bool>),
    /// `:review` / `:review on` (Some(true)), `:review off`.
    Review(bool),
    /// Commands that are app actions: `:tabnew`, `:e!`, `:help`, …
    Action(Box<dyn Action>),
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Command::Action(a) => write!(f, "Action({})", a.name()),
            Command::Nothing => write!(f, "Nothing"),
            Command::CloseTab => write!(f, "CloseTab"),
            Command::Quit => write!(f, "Quit"),
            Command::Line(l) => write!(f, "Line({l:?})"),
            Command::Tab(t) => write!(f, "Tab({t:?})"),
            Command::NoHighlight => write!(f, "NoHighlight"),
            Command::Wrap(w) => write!(f, "Wrap({w:?})"),
            Command::Review(on) => write!(f, "Review({on})"),
        }
    }
}

/// Parse a command (without the `:`). The error is the message to show.
pub fn parse(cmd: &str) -> Result<Command, String> {
    let cmd = cmd.trim();
    if let Ok(n) = cmd.parse::<u32>() {
        return Ok(Command::Line(Line::Number(n)));
    }
    let (name, arg) = match cmd.split_once(char::is_whitespace) {
        Some((n, a)) => (n, a.trim()),
        None => (cmd, ""),
    };
    let action = |a: Box<dyn Action>| Ok(Command::Action(a));
    match name {
        "$" => Ok(Command::Line(Line::Last)),
        "w" | "w!" | "write" | "wa" | "wa!" | "wall" | "up" | "update" => Ok(Command::Nothing),
        "q" | "q!" | "quit" | "quit!" | "wq" | "wq!" | "x" | "x!" | "xit" | "exit" | "clo" | "close" | "tabc"
        | "tabclose" | "bd" | "bdelete" => Ok(Command::CloseTab),
        "qa" | "qa!" | "qall" | "qall!" | "quitall" | "quita" | "wqa" | "wqa!" | "wqall" | "xa" | "xa!" | "xall" | "cq" => {
            Ok(Command::Quit)
        }
        "tabn" | "tabnext" | "bn" | "bnext" => Ok(Command::Tab(TabStep::Next)),
        "tabp" | "tabprevious" | "tabN" | "tabNext" | "bp" | "bprevious" | "bN" => Ok(Command::Tab(TabStep::Prev)),
        "tabfir" | "tabfirst" | "tabr" | "tabrewind" | "bf" | "bfirst" => Ok(Command::Tab(TabStep::First)),
        "tabl" | "tablast" | "bl" | "blast" => Ok(Command::Tab(TabStep::Last)),
        "tabnew" | "tabe" | "tabedit" | "new" | "enew" | "vnew" => action(Box::new(NewComparison)),
        "e" | "e!" | "edit" | "edit!" | "checkt" | "checktime" => action(Box::new(Refresh)),
        "noh" | "nohl" | "nohlsearch" => Ok(Command::NoHighlight),
        "h" | "help" => action(Box::new(ShowShortcuts)),
        "find" | "fin" | "files" | "ls" | "buffers" => action(Box::new(GotoFile)),
        "marks" | "bookmarks" => action(Box::new(ManageBookmarks)),
        "options" | "settings" => action(Box::new(OpenSettings)),
        "overview" | "ov" => action(Box::new(ShowOverview)),
        "trail" => action(Box::new(ShowTrail)),
        "review" | "rev" => match arg {
            "" | "on" => Ok(Command::Review(true)),
            "off" => Ok(Command::Review(false)),
            "status" | "coverage" | "help" => action(Box::new(ReviewCoverage)),
            "clear" => action(Box::new(ClearCoverage)),
            "done" | "round" => action(Box::new(FinishRound)),
            o => Err(format!("Unknown review command: {o} (on, off, status, clear, round)")),
        },
        "set" | "se" => match arg {
            "wrap" => Ok(Command::Wrap(Some(true))),
            "nowrap" => Ok(Command::Wrap(Some(false))),
            "wrap!" | "invwrap" => Ok(Command::Wrap(None)),
            "" => Err("Options: wrap, nowrap, wrap!".into()),
            o => Err(format!("Unknown option: {o}")),
        },
        _ => Err(format!("Not an editor command: {cmd}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> String {
        match parse(s) {
            Ok(c) => format!("{c:?}"),
            Err(e) => format!("Err({e})"),
        }
    }

    #[test]
    fn commands() {
        assert_eq!(p("q"), "CloseTab");
        assert_eq!(p("wq"), "CloseTab");
        assert_eq!(p("x"), "CloseTab");
        assert_eq!(p("w"), "Nothing");
        assert_eq!(p("qa!"), "Quit");
        assert_eq!(p("42"), "Line(Number(42))");
        assert_eq!(p("$"), "Line(Last)");
        assert_eq!(p("tabn"), "Tab(Next)");
        assert_eq!(p("set nowrap"), "Wrap(Some(false))");
        assert_eq!(p("set   wrap!"), "Wrap(None)");
        assert_eq!(p("noh"), "NoHighlight");
        assert_eq!(p("tabnew"), "Action(fastdiff::NewComparison)");
        assert_eq!(p("frobnicate"), "Err(Not an editor command: frobnicate)");
    }
}
