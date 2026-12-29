/// oberih test — вбудований тест-ранер.
/// Знаходить `test "назва" { … }` та всі fn що починаються з "test" і запускає їх.
/// Зелений = повернув 0 або true, червоний = будь-яка помилка або не 0.

use crate::parser::ast::{Program, Item};
use crate::compiler::Compiler;
use crate::vm::{VM, Value};

#[derive(Debug)]
pub struct TestResult {
    pub name:    String,
    pub passed:  bool,
    pub message: Option<String>,
    pub ms:      u128,
}

/// `test "назва"` → `назва`; звичайні `testFoo` лишаються як є.
fn display_name(n: &str) -> String {
    n.strip_prefix("test \"").and_then(|r| r.strip_suffix('"')).unwrap_or(n).to_string()
}

pub fn run_tests(program: &Program, filter: Option<&str>) -> Vec<TestResult> {
    // Знаходимо всі fn test*
    let test_fns: Vec<String> = program.items.iter()
        .filter_map(|item| {
            if let Item::Fn(f) = item {
                if f.name.starts_with("test") && f.params.is_empty() && filter.map_or(true, |p| f.name.contains(p)) {
                    return Some(f.name.clone());
                }
            }
            None
        })
        .collect();

    if test_fns.is_empty() {
        return vec![];
    }
    for (i, n) in test_fns.iter().enumerate() {
        if test_fns[..i].contains(n) {
            return vec![TestResult {
                name: display_name(n), passed: false,
                message: Some("тест з такою назвою оголошено двічі".into()), ms: 0,
            }];
        }
    }

    // Компілюємо один раз
    let module = match Compiler::new().compile_program(program) {
        Ok(m)  => m,
        Err(e) => {
            return vec![TestResult {
                name:    "compile".into(),
                passed:  false,
                message: Some(e.to_string()),
                ms:      0,
            }];
        }
    };

    let mut results = Vec::new();

    for name in &test_fns {
        let start = std::time::Instant::now();
        let module_clone = module.clone();
        let name_clone = name.clone();
        // Великий стек — див. vm::run_with_big_stack: глибока рекурсія в
        // тестованій функції не повинна класти процес цілого test runner'а.
        let call_result = crate::vm::run_with_big_stack(move || {
            let mut vm = VM::new(module_clone);
            vm.call_fn(&name_clone, vec![])
        });

        let (passed, message) = match call_result {
            Ok(Value::Bool(true))  => (true,  None),
            Ok(Value::Nil)         => (true,  None),  // void test — pass
            Ok(Value::Num(n)) if n == 0.0 => (true, None),
            Ok(Value::Bool(false)) => (false, Some("повернув false".into())),
            Ok(other) => (false, Some(format!("повернув {}", other))),
            Err(crate::vm::RuntimeError::General(msg)) => (false, Some(msg)),
            Err(crate::vm::RuntimeError::PropagateErr(v)) => {
                (false, Some(format!("незахоплений Err({})", v)))
            }
            Err(e) => (false, Some(e.to_string())),
        };

        let ms = start.elapsed().as_millis();
        results.push(TestResult { name: display_name(name), passed, message, ms });
    }

    results
}

/// Друкує результати одного файлу; повертає (пройшло, провалилось).
pub fn print_test_results(results: &[TestResult], label: Option<&str>) -> (usize, usize) {
    if results.is_empty() { return (0, 0); }
    let total  = results.len();
    let passed = results.iter().filter(|r| r.passed).count();
    if let Some(l) = label { println!("\n\x1b[1m{}\x1b[0m", l); }
    for r in results {
        if r.passed {
            println!("  \x1b[32m✓\x1b[0m {} \x1b[90m({}ms)\x1b[0m", r.name, r.ms);
        } else {
            println!("  \x1b[31m✗\x1b[0m {} \x1b[90m({}ms)\x1b[0m", r.name, r.ms);
            if let Some(msg) = &r.message {
                println!("      \x1b[31m{}\x1b[0m", msg);
            }
        }
    }
    (passed, total - passed)
}
