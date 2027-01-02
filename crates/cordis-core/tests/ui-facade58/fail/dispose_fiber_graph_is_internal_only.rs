use cordis_core::Context;

async fn attempt_graph_disposal(ctx: &Context) {
    let _ = ctx.dispose_fiber_graph().await;
}

fn main() {}
