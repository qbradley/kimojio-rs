// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

pub fn args(defaults: &[&str]) -> Vec<String> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    // All-target test runs and test discovery must not start a benchmark.
    if args.is_empty() || args.iter().any(|arg| arg == "--list" || arg == "--test") {
        std::process::exit(0);
    }
    // Cargo appends --bench after the user's arguments.
    if args.last().is_some_and(|arg| arg == "--bench") {
        args.pop();
    }
    if args.is_empty() {
        args.extend(defaults.iter().map(|arg| arg.to_string()));
    }
    args
}
