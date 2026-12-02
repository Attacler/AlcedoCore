use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;

/// ERROR events go to stderr, everything else to stdout.
pub struct SplitWriter;

impl<'a> MakeWriter<'a> for SplitWriter {
    type Writer = Box<dyn std::io::Write + Send + 'a>;

    fn make_writer(&'a self) -> Self::Writer {
        Box::new(std::io::stdout())
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        if *meta.level() == Level::ERROR {
            Box::new(std::io::stderr())
        } else {
            Box::new(std::io::stdout())
        }
    }
}
