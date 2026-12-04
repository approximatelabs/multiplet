//! Writers' helpers for the L2 effects log: where a node's log is, a fleet's key
//! and a VM's metered size. Which log a record goes to: `fleets`. The usage meter
//! (`execution_meter`) writes the incarnation records itself.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, LazyLock};

use num_bigint::BigInt;

use crate::errors::{Error, Result};
use multiplet_kernel::fs::normalize;

pub const LOG_DIR: &str = "effects";
pub const LOG_NAME: &str = "effects.log";

static ROOTS: LazyLock<Mutex<HashMap<PathBuf, Option<PathBuf>>>> = LazyLock::new(Default::default);

/// The control root a workspace belongs to: the parent of the nearest enclosing
/// `projects` directory that sits beside the controller's database. None for a
/// workspace outside any node (unit tests), where nothing is recorded.
/// Cached per process and workspace, `None` included.
pub fn control_root(work: &Path) -> Option<PathBuf> {
    let work = normalize(work);
    if let Some(found) = ROOTS.lock().unwrap().get(&work) {
        return found.clone();
    }
    let mut found = None;
    let mut parent = work.parent();
    while let Some(directory) = parent {
        if directory.file_name().is_some_and(|n| n == "projects") {
            // Path("projects/f").parents ends at "."; Path("/projects/f").parents at "/".
            let above = directory.parent().map(|p| if p.as_os_str().is_empty() { Path::new(".") } else { p });
            if let Some(above) = above {
                if above.join("control.sqlite").exists() {
                    found = Some(above.to_path_buf());
                    break;
                }
            }
        }
        parent = directory.parent();
    }
    ROOTS.lock().unwrap().insert(work, found.clone());
    found
}

pub fn log_path(root: &Path) -> PathBuf {
    normalize(root).join(LOG_DIR).join(LOG_NAME)
}

/// Drop this process's cached control root of `work` and below (an erased fleet's).
pub fn forget_workspace(work: &Path) {
    let work = normalize(work);
    ROOTS.lock().unwrap().retain(|path, _| !path.starts_with(&work));
}

/// `work` relative to `root`, with `/` separators: the fleet's key in the log.
pub fn fleet_key(root: &Path, work: &Path) -> Result<String> {
    let (root, work) = (normalize(root), normalize(work));
    let relative = if root == Path::new(".") && work.is_relative() { Ok(work.as_path()) } else { work.strip_prefix(&root) };
    match relative {
        Ok(rest) if rest.as_os_str().is_empty() || rest == Path::new(".") => Ok(".".into()),
        Ok(rest) => Ok(rest.to_string_lossy().into_owned()),
        Err(_) => Err(Error::invalid(format!("{} is not in the subpath of {}", work.display(), root.display()))),
    }
}

/// A CPU amount (decimal text such as `2` or `1.25`) in centi-CPUs, rounded up.
pub fn cpu_units(vm: &str, text: &str) -> Result<BigInt> {
    let invalid = || Error::invalid(format!("VM {vm}: CPU {text}"));
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().map_err(|_| invalid())?),
        None => (text, 0),
    };
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, mantissa.strip_prefix('+').unwrap_or(mantissa)),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    // value = digits * 10^scale centi-CPUs
    let scale = i32::try_from(fraction.len()).ok().and_then(|f| exponent.checked_add(2)?.checked_sub(f)).ok_or_else(invalid)?;
    if !(-40..=40).contains(&scale) {
        return Err(invalid());
    }
    let digits: BigInt = digits.parse().map_err(|_| invalid())?;
    let ten = BigInt::from(10).pow(scale.unsigned_abs());
    let units = if scale >= 0 {
        digits * ten
    } else {
        let (q, r) = (&digits / &ten, &digits % &ten);
        q + u8::from(!negative && r != BigInt::from(0))
    };
    Ok(if negative { -units } else { units })
}
