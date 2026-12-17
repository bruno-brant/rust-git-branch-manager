use std::io;

use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

use gibrama::app::{self, App};
use gibrama::cli::{self, Action};
use gibrama::git::{self, GitOperations};
use gibrama::ui;

fn main() -> Result<()> {
    // Answered before the repository is opened, so `-v` works anywhere rather
    // than failing with "not inside a git repository".
    if cli::parse(std::env::args().skip(1)) == Action::ShowVersion {
        println!("{}", cli::version_line());
        return Ok(());
    }

    let repo = git::open_repo()?;
    let mut app = App::new(git::RealGit::new(repo))?;

    // A previous update on Windows may have left the old image beside the new one.
    gibrama::update::clean_after_update();
    // An install that upgraded across the rename is still in a file called
    // git-branch-manager. Put it under the new name so `gibrama` works, and say
    // so once, since the command they just typed is about to stop existing.
    if let Some(moved) = gibrama::update::migrate_old_name() {
        eprintln!(
            "renamed this install to {} — run it as `gibrama` from now on",
            moved.display()
        );
    }
    app.start_update_check();

    let mut terminal = setup_terminal()?;
    let result = run(&mut terminal, &mut app);
    restore_terminal(&mut terminal)?;
    result?;

    // Switching to a branch that lives in a linked worktree means changing
    // directory, which a child process can't do for its parent shell. Print the
    // path on stdout — the only thing this program ever writes there — so a
    // wrapper can act on it:  cd "$(gibrama)"
    // stderr, like everything else the UI says: stdout is reserved below.
    if let Some(name) = &app.switched_to {
        eprintln!("switched to {name}");
    }

    if let Some(path) = app.switch_to_worktree {
        eprintln!("branch is checked out in a worktree; cd there with: cd \"$(gibrama)\"");
        println!("{}", path.display());
    }
    Ok(())
}

/// The UI is drawn on **stderr**, not stdout: stdout is reserved for the one
/// machine-readable line we may print on exit (the worktree path), so that
/// `cd "$(gibrama)"` captures the path and nothing else.
fn setup_terminal() -> Result<Terminal<CrosstermBackend<io::Stderr>>> {
    enable_raw_mode()?;
    let mut stderr = io::stderr();
    execute!(stderr, EnterAlternateScreen)?;
    Ok(Terminal::new(CrosstermBackend::new(stderr))?)
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stderr>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn run<G: GitOperations + Send + 'static>(
    terminal: &mut Terminal<CrosstermBackend<io::Stderr>>,
    app: &mut App<G>,
) -> Result<()> {
    loop {
        // Picks up worker-thread progress and advances the spinner; a no-op when
        // nothing is running.
        app.tick()?;
        terminal.draw(|f| ui::draw(f, app))?;

        if !event::poll(app.poll_interval())? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            // crossterm reports Press and Release on Windows; only act on Press.
            if key.kind != KeyEventKind::Press {
                continue;
            }
            app::handle_key(app, key.code, key.modifiers)?;
        }

        if app.should_quit {
            return Ok(());
        }
    }
}
