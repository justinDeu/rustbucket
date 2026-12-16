fn main() -> std::process::ExitCode {
    rb_tui::diagram_worker();
    rb_harness::cli::main()
}
