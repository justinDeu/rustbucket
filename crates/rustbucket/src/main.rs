fn main() -> anyhow::Result<()> {
    rb_tui::diagram_worker();
    rustbucket::main()
}
