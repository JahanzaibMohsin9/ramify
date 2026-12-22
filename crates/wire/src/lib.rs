//! The messages between the coordinator and the agents, and those between Virtax's init and a guest service.

pub mod agent {
    tonic::include_proto!("ramify");
}
pub mod init {
    tonic::include_proto!("virtax.init");
}

/// The guest service's name on the cluster.
pub const SERVICE: &str = "ramify";

/// The overlay address of a member. It never changes, in any fork.
#[must_use]
pub fn overlay_address(index: u32) -> std::net::Ipv4Addr {
    std::net::Ipv4Addr::new(10, 200, 0, index as u8)
}
