#[cfg(feature = "cuda")]
mod cuda_enabled {
    use cargo_warden::checks::collect_all_static_checks;
    use cargo_warden::checks::complexity::{
        ComplexityOptions, ComplexityPolicy, analyze_file, collect_complexity_with_policy,
    };
    use cargo_warden::config::{ComplexityConfig, WardenConfig};
    use cargo_warden::report::OutputFormat;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;

    #[test]
    fn test_cuda_simple_kernels_and_void_params() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("basic.cu");
        fs::write(
            &file,
            r#"
__global__ void add_vec(const float* a, const float* b, float* c, int n) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) c[i] = a[i] + b[i];
}

__device__ int constant_val(void) {
    return 42;
}

__host__ void launch(float* a, float* b, float* c, int n) {
    dim3 block(256);
    dim3 grid((n + 255) / 256);
    add_vec<<<grid, block>>>(a, b, c, n);
}
"#,
        )
        .unwrap();

        let reports = analyze_file(&file).unwrap();
        assert_eq!(reports.len(), 3);

        let add = reports
            .iter()
            .find(|r| r.function_name == "add_vec")
            .unwrap();
        assert_eq!(add.score, 1);
        assert_eq!(add.param_count, 4);
        assert_eq!(add.line_count, 4);
        assert_eq!(add.max_nesting, 1);

        let cv = reports
            .iter()
            .find(|r| r.function_name == "constant_val")
            .unwrap();
        assert_eq!(cv.score, 0);
        assert_eq!(cv.param_count, 0);

        let launch = reports
            .iter()
            .find(|r| r.function_name == "launch")
            .unwrap();
        assert_eq!(launch.score, 0);
        assert_eq!(launch.param_count, 4);
    }

    #[test]
    fn test_cuda_nested_control_flow_and_boolean_sequences() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("control.cu");
        fs::write(
            &file,
            r#"
__device__ int branch_eval(int x) {
    if (x > 0 && x < 10 || x == 42) {
        return 1;
    } else if (x < 0) {
        return 2;
    } else {
        switch (x) {
            case 1:
                for (int i = 0; i < 3; ++i) {
                    if (i == 1) return i;
                }
                break;
            default:
                break;
        }
    }
    return 0;
}

__host__ int loops_and_lambda(int n) {
    while (n > 0) {
        auto fn = [&](int v) {
            return v > 0 ? v : -v;
        };
        do {
            if (n == 2) goto done;
            --n;
        } while (n > 0);
        fn(n);
    }
done:
    try {
        return n;
    } catch (...) {
        if (n < 0) n = 0;
    }
    return n;
}

__device__ bool all_and(bool a, bool b, bool c, bool d) {
    return a && b && c && d;
}

__device__ bool mixed_ops(bool a, bool b, bool c) {
    return a && b || c;
}

__device__ bool alternating(bool a, bool b, bool c, bool d) {
    return a && b || c && d;
}

__device__ bool call_isolated(bool a, bool b, bool c) {
    return all_and(a && b, true, true, true) || c;
}
"#,
        )
        .unwrap();

        let reports = analyze_file(&file).unwrap();
        let by_name = |name: &str| {
            reports
                .iter()
                .find(|r| r.function_name == name)
                .unwrap_or_else(|| panic!("missing function {name}"))
        };

        // if(1) + &&(1) + ||(1) + else if(1) + else(1) + switch(1+1=2) + for(1+2=3) + if(1+3=4) = 14
        assert_eq!(by_name("branch_eval").score, 14);
        assert_eq!(by_name("branch_eval").max_nesting, 4);

        // while(1) + ternary in lambda(1+2=3) + do(1+1=2) + if(1+2=3) + goto(1) + catch(1) + if(1+1=2) = 13
        assert_eq!(by_name("loops_and_lambda").score, 13);
        assert_eq!(by_name("loops_and_lambda").max_nesting, 3);

        assert_eq!(by_name("all_and").score, 1);
        assert_eq!(by_name("mixed_ops").score, 2);
        assert_eq!(by_name("alternating").score, 3);
        assert_eq!(by_name("call_isolated").score, 2);
    }

    #[test]
    fn test_cuda_templates_methods_headers_and_policy() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::write(
            root.join("ops.cuh"),
            r#"
template <typename T>
__global__ void scale_kernel(T* data, T factor, int n, int stride, int offset) {
    int i = blockIdx.x * blockDim.x + threadIdx.x;
    if (i < n) {
        data[i * stride + offset] *= factor;
    }
}

struct Accumulator {
    float value;
    __device__ void add(float x) {
        if (x > 0.0f) {
            if (x > 1.0f) {
                if (x > 2.0f) {
                    value += x;
                }
            }
        }
    }
};
"#,
        )
        .unwrap();

        fs::write(
            root.join("legacy.cu"),
            r#"
// warden:allow(complexity: legacy kernel)
__global__ void legacy_kernel(int x) {
    if (x > 0) {
        if (x > 1) {
            if (x > 2) {}
        }
    }
}
"#,
        )
        .unwrap();

        fs::write(
            root.join("ops_test.cu"),
            r#"
__host__ void test_ignored(int x) {
    if (x > 0) {
        if (x > 1) {
            if (x > 2) {}
        }
    }
}
"#,
        )
        .unwrap();

        let exts = vec!["cu".to_string(), "cuh".to_string()];
        let (reports, files_scanned, diags) = collect_complexity_with_policy(
            &[root.to_path_buf()],
            &ComplexityOptions {
                base_dir: root,
                max_complexity: 2,
                ignore_tests: true,
                ignore_patterns: &[],
                respect_gitignore: false,
                changeset: None,
                emit_text: false,
            },
            &ComplexityPolicy {
                max_function_lines: Some(6),
                max_nesting: Some(2),
                max_params: Some(4),
                overrides: &[],
                extensions: &exts,
            },
        )
        .unwrap();

        assert_eq!(files_scanned, 2); // ops_test.cu skipped
        assert!(reports.iter().any(|r| r.function_name == "scale_kernel"));
        assert!(reports.iter().any(|r| r.function_name == "add"));

        assert!(
            diags.iter().any(
                |d| d.rule_id == "warden/function-params" && d.message.contains("scale_kernel")
            )
        );
        assert!(
            diags
                .iter()
                .any(|d| d.rule_id == "warden/complexity" && d.message.contains("add()"))
        );
        assert!(
            diags
                .iter()
                .any(|d| d.rule_id == "warden/nesting-depth" && d.message.contains("add()"))
        );
        assert!(
            diags
                .iter()
                .any(|d| d.rule_id == "warden/function-length" && d.message.contains("add()"))
        );
        let legacy = diags
            .iter()
            .find(|d| d.rule_id == "warden/complexity" && d.message.contains("legacy_kernel"))
            .unwrap();
        assert!(legacy.suppressed);
    }

    #[test]
    fn test_ast_pipeline_mixed_rust_and_cuda() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();

        fs::write(
            root.join("src/host.rs"),
            r#"
pub fn rs_complex(x: i32) {
    if x > 0 {
        if x > 1 {
            if x > 2 {}
        }
    }
}
"#,
        )
        .unwrap();

        fs::write(
            root.join("src/kernel.cu"),
            r#"
__global__ void cu_complex(int x) {
    if (x > 0) {
        if (x > 1) {
            if (x > 2) {}
        }
    }
}
"#,
        )
        .unwrap();

        let config = WardenConfig {
            complexity: Some(ComplexityConfig {
                max: 2,
                paths: vec![PathBuf::from("src")],
                ignore_tests: true,
                ignore: Vec::new(),
                respect_gitignore: false,
                extensions: vec!["rs".to_string(), "cu".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };

        let diags = collect_all_static_checks(
            &config,
            root,
            &cargo_warden::checks::StaticRunOptions {
                format: OutputFormat::Json,
                parallel: true,
                ..Default::default()
            },
        )
        .unwrap();

        assert!(diags.iter().any(|d| d.message.contains("rs_complex()")));
        assert!(diags.iter().any(|d| d.message.contains("cu_complex()")));
    }
}

#[cfg(not(feature = "cuda"))]
mod cuda_disabled {
    use cargo_warden::checks::complexity::{
        ComplexityOptions, ComplexityPolicy, analyze_file, collect_complexity_with_policy,
    };
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_cuda_skipped_gracefully_without_feature() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let cu_path = root.join("kernel.cu");
        fs::write(
            &cu_path,
            "__global__ void k(int x) { if (x > 0) { if (x > 1) {} } }\n",
        )
        .unwrap();
        fs::write(root.join("lib.rs"), "pub fn ok() -> i32 { 1 }\n").unwrap();

        let err = analyze_file(&cu_path).unwrap_err();
        assert!(err.to_string().contains("cuda"));

        let exts = vec!["rs".to_string(), "cu".to_string()];
        let (reports, files_scanned, diags) = collect_complexity_with_policy(
            &[root.to_path_buf()],
            &ComplexityOptions {
                base_dir: root,
                max_complexity: 2,
                ignore_tests: true,
                ignore_patterns: &[],
                respect_gitignore: false,
                changeset: None,
                emit_text: false,
            },
            &ComplexityPolicy {
                extensions: &exts,
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(files_scanned, 1);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].function_name, "ok");
        assert!(diags.is_empty());
    }
}
