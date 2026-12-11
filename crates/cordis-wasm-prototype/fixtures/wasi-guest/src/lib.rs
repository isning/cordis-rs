wit_bindgen::generate!({ path: "wit", world: "plugin", generate_all });

use cordis::plugin::context::Context;
use cordis::plugin::types::{PluginDescriptor, ValueNode, ValuePacket};
use exports::cordis::plugin::guest_plugin::{
    CloseReason, Guest, GuestError, GuestPluginInstance, PluginInstance,
};

struct Component;
struct Instance(Context);

fn guest_error(code: &str, error: impl core::fmt::Debug) -> GuestError {
    GuestError {
        code: code.into(),
        message: format!("{error:?}"),
    }
}

impl GuestPluginInstance for Instance {
    fn invoke(&self, _callback: u32, call: ValuePacket) -> Result<ValuePacket, GuestError> {
        let _generation = self.0.generation();
        Ok(call)
    }
    fn invoke_capability(
        &self,
        _callback: u32,
        call: ValuePacket,
        _owners: Vec<cordis::plugin::portable_capability::CapabilityOwner>,
        _borrows: Vec<cordis::plugin::portable_capability::CapabilityReference>,
        _senders: Vec<cordis::plugin::portable_capability::CapabilityStreamSender>,
        _receivers: Vec<cordis::plugin::portable_capability::CapabilityStreamReceiver>,
    ) -> Result<ValuePacket, GuestError> {
        Ok(call)
    }
    fn invoke_around(
        &self,
        callback: u32,
        _call: ValuePacket,
        _next: cordis::plugin::portable_event::Continuation,
    ) -> Result<ValuePacket, cordis::plugin::portable_event::AroundError> {
        Err(cordis::plugin::portable_event::AroundError::Guest(
            GuestError {
                code: "wasi/unexpected-around-callback".into(),
                message: format!("unexpected Around callback {callback}"),
            },
        ))
    }
    fn close(&self, _reason: CloseReason) -> Result<(), GuestError> {
        Ok(())
    }
}

impl Guest for Component {
    type PluginInstance = Instance;
    fn descriptor() -> PluginDescriptor {
        PluginDescriptor {
            id: "cordis.fixture.wasi".into(),
            world_coordinate: "cordis:plugin/plugin@0.1.0".into(),
            value_schema: "cordis:value-packet@0.1.0".into(),
            services: vec![],
            events: vec![],
            effect_contracts: vec![],
        }
    }
    fn activate(ctx: Context, config: ValuePacket) -> Result<PluginInstance, GuestError> {
        let command = match config.nodes.get(config.root as usize) {
            Some(ValueNode::Text(command)) => Some(command.as_str()),
            _ => None,
        };
        let directories = wasi::filesystem::preopens::get_directories();
        if !directories.iter().any(|(_, path)| path == "/") {
            return Err(GuestError {
                code: "filesystem".into(),
                message: "host filesystem root is not preopened".into(),
            });
        }
        let root = directories
            .iter()
            .find_map(|(descriptor, path)| (path == "/").then_some(descriptor))
            .expect("the checked root preopen remains present");
        let root_type = root
            .get_type()
            .map_err(|error| guest_error("filesystem", error))?;
        if root_type != wasi::filesystem::types::DescriptorType::Directory {
            return Err(GuestError {
                code: "filesystem".into(),
                message: format!("host root descriptor has type {root_type:?}"),
            });
        }
        let network = wasi::sockets::instance_network::instance_network();
        let socket = match wasi::sockets::tcp_create_socket::create_tcp_socket(
            wasi::sockets::network::IpAddressFamily::Ipv4,
        ) {
            Ok(socket) => {
                if socket.address_family() != wasi::sockets::network::IpAddressFamily::Ipv4 {
                    return Err(GuestError {
                        code: "network".into(),
                        message: "host created a socket with the wrong address family".into(),
                    });
                }
                Some(socket)
            }
            Err(error) if command.is_some_and(|value| value.starts_with("network-error")) => {
                return Err(guest_error("network", error));
            }
            Err(_) => None,
        };
        let _time = wasi::clocks::monotonic_clock::now();
        let _random = wasi::random::random::get_random_u64();
        let _environment = wasi::cli::environment::get_environment();
        let streams = (
            wasi::cli::stdin::get_stdin(),
            wasi::cli::stdout::get_stdout(),
            wasi::cli::stderr::get_stderr(),
        );
        streams
            .2
            .blocking_write_and_flush(b"cordis-wasi-stdio-probe\n")
            .map_err(|error| guest_error("stdio", error))?;
        let _generation = ctx.generation();
        if command == Some("spin") {
            loop {
                core::hint::black_box((&directories, &network, &socket, &streams));
                core::hint::spin_loop();
            }
        }
        Ok(PluginInstance::new(Instance(ctx)))
    }
}

export!(Component);
