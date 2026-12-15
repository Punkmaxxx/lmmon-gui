use std::process::Command;

fn extract_flag<'a>(line: &'a str, flag: &str) -> Option<&'a str> {
    let pattern = format!("--{} ", flag);
    let idx = line.find(&pattern)?;
    let start = idx + pattern.len();
    let rest = &line[start..];
    let end = rest.find(' ').unwrap_or(rest.len());
    Some(&rest[..end])
}

fn main() {
    let output = Command::new("ps")
        .args(["aux"])
        .output()
        .expect("ps aux failed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut count = 0;

    for line in stdout.lines() {
        if !line.contains("llama-server") || !line.contains("--model") {
            continue;
        }
        count += 1;
        let port = extract_flag(line, "--port");
        let model_path = extract_flag(line, "--model");
        let api_key = extract_flag(line, "--api-key");
        let pid = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok());

        println!(
            "LINE {}: pid={:?} port={:?} model={:?} key={:?}",
            count,
            pid,
            port,
            model_path,
            api_key.map(|k| format!("{}...", &k[..8.min(k.len())]))
        );
    }

    if count == 0 {
        println!("NO llama-server --model processes found!");
        // Print all llama-server lines for debugging
        for line in stdout.lines() {
            if line.contains("llama-server") {
                println!("  RAW: {}", &line[..200.min(line.len())]);
            }
        }
    }
}
