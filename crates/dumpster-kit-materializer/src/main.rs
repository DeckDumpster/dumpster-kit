use dumpster_kit_materializer::{Declaration, Result, explain, request_rebuild, run, source};
use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: dumpster-kit-materializer <command> <declaration.toml> ...
  run     <declaration>                               keep the copies right until killed
  add     <declaration> [owner...]                    add the log and triggers (default: every owner)
  remove  <declaration> [owner...]                    remove both, in one transaction per file
  rebuild <declaration> <view> <copy> [owner]         build one copy again
  explain <declaration> <view> <copy> [owner]         what is known about one copy";

/// Adds or removes, file by file; one that fails does not stop the others.
fn each_owner(decl: &Declaration, named: &[&str], add: bool) -> Result<ExitCode> {
    let owners = match named {
        [] => source::owners(decl)?,
        _ => named.iter().map(|o| o.to_string()).collect(),
    };
    let mut code = ExitCode::SUCCESS;
    for owner in owners {
        let file = source::owner_file(decl, &owner);
        let done = if add {
            source::add(decl, &file).map(|wrote| if wrote { "added" } else { "already there" })
        } else {
            source::remove(&file).map(|()| "removed")
        };
        match done {
            Ok(what) => println!("{owner}: {what}"),
            Err(e) => {
                eprintln!("{owner}: {e}");
                code = ExitCode::FAILURE;
            }
        }
    }
    Ok(code)
}

fn command(args: &[&str]) -> Result<ExitCode> {
    let [command, declaration, rest @ ..] = args else {
        eprintln!("{USAGE}");
        return Ok(ExitCode::from(2));
    };
    let decl = Declaration::load(Path::new(declaration))?;
    match (*command, rest) {
        ("run", []) => run(&decl)?,
        ("add", owners) => return each_owner(&decl, owners, true),
        ("remove", owners) => return each_owner(&decl, owners, false),
        ("rebuild", [view, copy, owner @ ..]) if owner.len() <= 1 => {
            request_rebuild(&decl, view, copy, owner.first().copied())?;
        }
        ("explain", [view, copy, owner @ ..]) if owner.len() <= 1 => {
            print!("{}", explain(&decl, view, copy, owner.first().copied())?);
        }
        _ => {
            eprintln!("{USAGE}");
            return Ok(ExitCode::from(2));
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    command(&args).unwrap_or_else(|e| {
        eprintln!("materializer: {e}");
        ExitCode::FAILURE
    })
}
