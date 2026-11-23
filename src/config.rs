//! Kernel configuration: `key=value` settings from the kernel command line, falling back to
//! /ANKYLO.CFG on the boot disk (`#` comments, one setting per line).

use crate::{fs, multiboot};
use alloc::string::String;
use alloc::vec::Vec;
use spin::Once;

pub const FILE: &str = "/ANKYLO.CFG";

static FILE_SETTINGS: Once<Vec<(String, String)>> = Once::new();

fn parse(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (String::from(k.trim()), String::from(v.trim())))
        .collect()
}

/// Load the config file (call after `fs::mount`). Returns how many settings it had.
pub fn load() -> Option<usize> {
    let text = fs::read_file(FILE).ok()?;
    let settings = parse(core::str::from_utf8(&text).unwrap_or(""));
    let n = settings.len();
    FILE_SETTINGS.call_once(|| settings);
    Some(n)
}

/// Look up `key`: kernel command line first, then the config file.
pub fn get(key: &str) -> Option<String> {
    let from_cmdline = multiboot::get()
        .cmdline()
        .split_whitespace()
        .filter_map(|w| w.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| String::from(v));
    from_cmdline.or_else(|| {
        FILE_SETTINGS.get()?.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    })
}

/// All settings with their source, for the `config` command.
pub fn all() -> Vec<(String, String, &'static str)> {
    let mut out: Vec<(String, String, &'static str)> = multiboot::get()
        .cmdline()
        .split_whitespace()
        .filter_map(|w| w.split_once('='))
        .map(|(k, v)| (String::from(k), String::from(v), "cmdline"))
        .collect();
    for (k, v) in FILE_SETTINGS.get().into_iter().flatten() {
        if !out.iter().any(|(ok, _, _)| ok == k) {
            out.push((k.clone(), v.clone(), FILE));
        }
    }
    out
}
