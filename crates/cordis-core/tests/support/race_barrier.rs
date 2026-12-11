//! Test-only, single-use boundary. Channels retain early arrivals and releases.
use tokio::sync::oneshot;

pub struct Boundary {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}
pub struct Control {
    stage: &'static str,
    entered: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}
pub fn boundary(stage: &'static str) -> (Boundary, Control) {
    let (entered, arrival) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    (
        Boundary {
            entered,
            release: resume,
        },
        Control {
            stage,
            entered: arrival,
            release,
        },
    )
}
impl Boundary {
    pub async fn stop(self) {
        let _ = self.entered.send(());
        self.release
            .await
            .expect("controller dropped before release");
    }

    pub fn stop_blocking(self) {
        let _ = self.entered.send(());
        self.release
            .blocking_recv()
            .expect("controller dropped before release");
    }
}
impl Control {
    pub async fn entered(&mut self) {
        (&mut self.entered)
            .await
            .unwrap_or_else(|_| panic!("boundary {} abandoned", self.stage));
    }
    pub fn release(self) {
        self.release
            .send(())
            .unwrap_or_else(|_| panic!("boundary {} worker abandoned", self.stage));
    }
}
