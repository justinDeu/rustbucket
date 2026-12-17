fn main() -> anyhow::Result<()> {
    #[cfg(feature = "tui")]
    rb_tui::diagram_worker();
    rustbucket::main()
}
