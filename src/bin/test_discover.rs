fn extract_flag<'a>(line: &'a str, flag: &str) -> Option<&'a str> {
    // NOTE: flag should NOT include '--' prefix; the function adds it
    let pattern = format!("--{} ", flag);
    let idx = line.find(&pattern)?;
    let start = idx + pattern.len();
    let rest = &line[start..];
    let end = rest.find(' ').unwrap_or(rest.len());
    Some(&rest[..end])
}

fn main() {
    let output = std::process::Command::new("ps")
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
        let port = extract_flag(line, "port");
        let model_path = extract_flag(line, "model");
        let api_key = extract_flag(line, "api-key");
        let pid = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u32>().ok());

        if let (Some(port), Some(model_path), Some(pid)) = (port, model_path, pid) {
            let name = std::path::Path::new(model_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown");
            let key_preview = api_key
                .map(|k| {
                    let k8: String = k.chars().take(8).collect();
                    format!("{}...", k8)
                })
                .unwrap_or_else(|| "NONE".to_string());

            println!(
                "FOUND: pid={} port={} model='{}' key={}",
                pid, port, name, key_preview
            );
        } else {
            println!(
                "INCOMPLETE: pid={:?} port={:?} model={:?} key={:?}",
                pid, port, model_path, api_key
            );
        }
    }

    if count == 0 {
        println!("NO llama-server --model processes found!");
        eprintln!("DEBUG: Dumping all ps aux lines containing 'llama-server':");
        for line in stdout.lines() {
            if line.contains("llama-server") {
                eprintln!("  {}", &line[..200.min(line.len())]);
            }
        }
    }
}
