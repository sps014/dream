use super::run::{capture, check, fixture_command, fixture_compiler};
use dream::driver::test::TestHost;
use dream::driver::toolchain::ToolchainConfig;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::{RngAlgorithm, RngSeed, TestRunner};
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;

struct Case {
    body: String,
    expected: String,
}

const OPERATORS: [&str; 7] = ["+", "-", "*", "<<", ">>", "/", "%"];

fn arithmetic(left: i32, right: i32, op: usize) -> [Case; 2] {
    let right = if op >= 5 && right == 0 { 1 } else { right };
    let operator = OPERATORS[op];
    let result = match op {
        0 => left.wrapping_add(right),
        1 => left.wrapping_sub(right),
        2 => left.wrapping_mul(right),
        3 => left.wrapping_shl(right as u32),
        4 => left.wrapping_shr(right as u32),
        5 => left.wrapping_div(right),
        _ => left.wrapping_rem(right),
    };
    [
        Case {
            body: format!("    System.println(({left}) {operator} ({right}));\n"),
            expected: result.to_string(),
        },
        Case {
            body: format!("    System.println(apply_{op}({left}, {right}));\n"),
            expected: result.to_string(),
        },
    ]
}

fn order(start: i32, replacement: i32, value: i32) -> [Case; 3] {
    let sum = start.wrapping_add(value);
    [
        Case {
            body: format!(
                "    observed = {start};\n    System.println(observed + change({replacement}, {value}));\n"
            ),
            expected: sum.to_string(),
        },
        Case {
            body: format!(
                "    observed = {start};\n    System.println(apply_0(observed, change({replacement}, {value})));\n"
            ),
            expected: sum.to_string(),
        },
        Case {
            body: format!(
                "    let x: int = {start};\n    System.println(apply_0(x, apply_0(x++, x)));\n"
            ),
            expected: start
                .wrapping_add(start)
                .wrapping_add(start.wrapping_add(1))
                .to_string(),
        },
    ]
}

fn cases(seed: u64, count: usize) -> Vec<Case> {
    let mut runner = TestRunner::new(ProptestConfig {
        rng_seed: RngSeed::Fixed(seed),
        rng_algorithm: RngAlgorithm::ChaCha,
        ..ProptestConfig::default()
    });
    let input = (
        any::<i32>(),
        any::<i32>(),
        any::<i32>(),
        0u8..OPERATORS.len() as u8,
    );
    let mut cases = vec![
        Case {
            body: "    System.println(18446744073709551615uL > 0uL);\n".into(),
            expected: "true".into(),
        },
        Case {
            body: "    let i: byte = 200b;\n    let steps = 0;\n    while i < 240b {\n        steps = steps + 1;\n        i = i + 130b;\n    }\n    System.println(steps);\n".into(),
            expected: "20".into(),
        },
    ];
    for (op, right) in [1, -1, -1, 32, 31, -1, -1].into_iter().enumerate() {
        cases.extend(arithmetic(i32::MIN, right, op));
        cases.extend(arithmetic(i32::MAX, right, op));
    }
    for _ in 0..count {
        let (left, right, value, op) = input.new_tree(&mut runner).unwrap().current();
        cases.extend(arithmetic(left, right, usize::from(op)));
        cases.extend(order(left, right, value));
    }
    cases
}

fn program<'a>(cases: &[&'a Case]) -> (String, Vec<&'a str>) {
    let mut source = String::from(
        "import system;\n\nlet observed: int = 0;\n\n@noinline\nfun change(replacement: int, value: int): int {\n    observed = replacement;\n    return value;\n}\n",
    );
    for (op, symbol) in OPERATORS.into_iter().enumerate() {
        writeln!(
            source,
            "\n@noinline\nfun apply_{op}(left: int, right: int): int {{\n    return left {symbol} right;\n}}"
        )
        .unwrap();
    }
    for (index, case) in cases.iter().enumerate() {
        writeln!(source, "\nfun case_{index}(): void {{\n{}}}", case.body).unwrap();
    }
    source.push_str("\nfun main(): void {\n");
    for index in 0..cases.len() {
        writeln!(source, "    case_{index}();").unwrap();
    }
    source.push_str("}\n");
    (
        source,
        cases.iter().map(|case| case.expected.as_str()).collect(),
    )
}

#[derive(Clone, Copy, Debug)]
enum Profile {
    Reference,
    Debug,
    Release,
}

fn run(
    config: &Arc<ToolchainConfig>,
    host: TestHost,
    profile: Profile,
    cases: &[&Case],
) -> Result<(), String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let input = directory.path().join("differential.dream");
    let (source, expected) = program(cases);
    std::fs::write(&input, source).map_err(|error| error.to_string())?;
    let release = matches!(profile, Profile::Release);
    let (mut compiler, output) = fixture_compiler(host, release, directory.path(), config);
    if matches!(profile, Profile::Reference) {
        compiler = compiler.with_reference_mir();
    }
    compiler
        .compile(
            &input.to_string_lossy().into_owned(),
            &output.to_string_lossy(),
        )
        .map_err(|error| format!("compile failed: {error}"))?;
    let command = fixture_command(host, release, config, &output)?;
    let result = check(|| capture(command, None))?;
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    if !result.status.success() {
        return Err(format!(
            "guest exited with {}\n{stdout}\n{stderr}",
            result.status
        ));
    }
    let actual: Vec<_> = stdout.lines().collect();
    if actual != expected {
        let index = actual
            .iter()
            .zip(&expected)
            .position(|(a, b)| a != b)
            .unwrap_or(actual.len().min(expected.len()));
        return Err(format!(
            "case {index}: expected {:?}, got {:?} ({} expected lines, {} actual lines)",
            expected.get(index),
            actual.get(index),
            expected.len(),
            actual.len()
        ));
    }
    Ok(())
}

/// Discard chunks only when the reduced program still fails. A bounded search
/// keeps a compiler-wide failure from spending the CI timeout on reduction.
fn minimize(mut cases: Vec<&Case>, mut fails: impl FnMut(&[&Case]) -> bool) -> Vec<&Case> {
    for _ in 0..8 {
        if cases.len() <= 1 {
            break;
        }
        let (left, right) = cases.split_at(cases.len() / 2);
        if fails(left) {
            cases = left.to_vec();
        } else if fails(right) {
            cases = right.to_vec();
        } else {
            break;
        }
    }
    cases
}

#[test]
fn differential_reduction_keeps_the_failure() {
    let all = cases(42, 1);
    let selected = &all[3];
    let refs = all.iter().collect();
    let reduced = minimize(refs, |part| {
        part.iter().any(|case| std::ptr::eq(*case, selected))
    });
    assert!(matches!(reduced.as_slice(), [case] if std::ptr::eq(*case, selected)));
}

#[test]
#[ignore = "native and Node differential suite; scripts/test_corpus.py --differential"]
fn differential_profiles() {
    let seed = std::env::var("DREAM_DIFFERENTIAL_SEED")
        .map_or(42, |value| value.parse().expect("seed must be a u64"));
    let count = std::env::var("DREAM_DIFFERENTIAL_CASES").map_or(16, |value| {
        value.parse().expect("case count must be an integer")
    });
    let config = Arc::new(ToolchainConfig::default());
    let cases = cases(seed, count);
    let refs: Vec<_> = cases.iter().collect();
    println!(
        "Dream differential seed {seed}, {count} generated inputs, {} cases",
        cases.len()
    );
    for host in [TestHost::Native, TestHost::Node] {
        for profile in [Profile::Reference, Profile::Debug, Profile::Release] {
            if let Err(error) = run(&config, host, profile, &refs) {
                let reduced = minimize(refs.clone(), |part| {
                    run(&config, host, profile, part).is_err()
                });
                let (source, _) = program(&reduced);
                let report =
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/differential/failure.dream");
                let saved = std::fs::create_dir_all(report.parent().unwrap())
                    .and_then(|()| std::fs::write(&report, &source))
                    .map(|()| report.display().to_string())
                    .unwrap_or_else(|err| err.to_string());
                panic!("seed {seed}, {host:?} {profile:?}: {error}\nreproducer: {saved}\n{source}");
            }
            println!("PASS {host:?} {profile:?}");
        }
    }
}
