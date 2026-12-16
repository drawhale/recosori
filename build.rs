fn main() {
    // 테스트가 화면 요소를 이름으로 찾을 수 있게, 릴리스가 아닌 빌드에는 요소 정보를 넣는다.
    let debug = std::env::var("PROFILE").as_deref() != Ok("release");
    let config = slint_build::CompilerConfiguration::new().with_debug_info(debug);
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile ui/app.slint");
}
