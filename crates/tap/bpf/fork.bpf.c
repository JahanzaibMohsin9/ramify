/* SPDX-License-Identifier: GPL-2.0-only
 *
 * Lets a fork go on under the addresses that its machines had, beside the originals that still have them.
 *
 * Virtax gives every machine of a cluster an address of its own. Here a fork's packets between its own machines go
 * from tap to tap under the old addresses, and never meet the others. What goes to the world outside gets the new
 * address on its way out, and the old one on its way in, so Virtax's own programs and rules hold for it as ever.
 *
 * Between machines on two servers a packet travels under the new addresses, for that is what Virtax's tunnel carries,
 * and gets the old ones back before the receiver sees it.
 *
 * A machine that is not ready yet, or has not had what was under way when it was captured, is given nothing: what the
 * others send it waits, and comes after that.
 */
#include "kernel.h"

char LICENSE[] SEC("license") = "GPL";

#define PEERS 64
#define HELD 2

struct peer {
	__be32 was, is;		/* its address before the fork, and the one that Virtax gave it */
	__u32 tap;		/* 0 when it is on another server, or not known yet */
	__u32 open;		/* it has what was under way */
	__u32 holding;		/* packets for it wait with the user */
	__u32 lost;
	__u8 mac[8];		/* as its card last said */
	__u8 gateway[8];
	__u64 sent, waited;
	__u32 filled;		/* what waited in its queue when the user last gave it a packet */
	__u32 settled;		/* 1 when it was told its address (DHCP), 2 when it has used it since */
	__u32 there;		/* it is on another server, where its programs are in place */
	__u32 unused;
};

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, PEERS);
	__uint(map_flags, BPF_F_MMAPABLE);
	__type(key, __u32);
	__type(value, struct peer);
} peers SEC(".maps");
/* A tap, an old address and a new address, each to its peer. */
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, PEERS);
	__type(key, __u32);
	__type(value, __u32);
} taps SEC(".maps"), were SEC(".maps"), are SEC(".maps");
struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 256 << 20);
} out SEC(".maps");

/* Puts another address in the place of one, and mends both checksums. */
static __always_inline void address(struct __sk_buff *skb, struct ip *ip, __u32 at, __be32 was, __be32 is)
{
	__u32 above = IP + (ip->version & 15) * 4;

	if (!(ip->fragment & bpf_htons(0x1fff))) {
		if (ip->protocol == 6)
			bpf_l4_csum_replace(skb, above + 16, was, is, BPF_F_PSEUDO_HDR | 4);
		else if (ip->protocol == 17)
			bpf_l4_csum_replace(skb, above + 6, was, is, BPF_F_PSEUDO_HDR | BPF_F_MARK_MANGLED_0 | 4);
	}
	bpf_l3_csum_replace(skb, IP + __builtin_offsetof(struct ip, sum), was, is, 4);
	bpf_skb_store_bytes(skb, IP + at, &is, 4, 0);
}

static __always_inline void held(struct __sk_buff *skb, struct peer *for_whom, __u32 to, __u32 from)
{
	__sync_fetch_and_add(&for_whom->holding, 1);
	if (copied(skb, &out, HELD, to, from, 0, bpf_ktime_get_ns())) {
		__sync_fetch_and_add(&for_whom->waited, 1);
		return;
	}
	__sync_fetch_and_sub(&for_whom->holding, 1);
	__sync_fetch_and_add(&for_whom->lost, 1);
}

static __always_inline int answer(struct __sk_buff *skb, struct peer *own)
{
	struct ethernet head;
	struct arp arp;
	__be32 asked;

	if (bpf_skb_load_bytes(skb, IP, &arp, sizeof(arp)))
		return TCX_DROP;
	asked = arp.target;
	/* A machine that asks for its own address looks whether another has it. */
	if (arp.operation != bpf_htons(1) || !arp.sender || asked == own->was || asked == own->is)
		return TCX_DROP;
	__builtin_memcpy(head.to, arp.sender_mac, 6);
	__builtin_memcpy(head.from, own->gateway, 6);
	head.kind = ETH_ARP;
	arp.operation = bpf_htons(2);
	__builtin_memcpy(arp.target_mac, arp.sender_mac, 6);
	__builtin_memcpy(arp.sender_mac, own->gateway, 6);
	arp.target = arp.sender;
	arp.sender = asked;
	bpf_skb_store_bytes(skb, 0, &head, sizeof(head), 0);
	bpf_skb_store_bytes(skb, IP, &arp, sizeof(arp), 0);
	return bpf_redirect(skb->ifindex, 0);
}

/* A machine that asks for its address (DHCP) asks for the one it had, and Virtax would refuse it. So it is asked, and
 * answers, in the words of the new one, and the machine keeps the old. */
#define DHCP (IP + 20 + 8)
#define DHCP_CLIENT_IS 12
#define DHCP_YOU_ARE 16
#define DHCP_OPTIONS 240
#define DHCP_ASKS_FOR 50

struct walk {
	struct __sk_buff *skb;
	__u32 at;
	__be32 was, is;
};

static long option(__u32 i, struct walk *walk)
{
	__u8 head[2] = {};
	__be32 asked;

	if (bpf_skb_load_bytes(walk->skb, walk->at, head, 1) || head[0] == 255)
		return 1;
	if (!head[0]) {
		walk->at++;
		return 0;
	}
	if (bpf_skb_load_bytes(walk->skb, walk->at, head, 2))
		return 1;
	if (head[0] == DHCP_ASKS_FOR && head[1] == 4) {
		if (!bpf_skb_load_bytes(walk->skb, walk->at + 2, &asked, 4) && asked == walk->was)
			bpf_skb_store_bytes(walk->skb, walk->at + 2, &walk->is, 4, 0);
		return 1;
	}
	walk->at += 2 + head[1];
	return 0;
}

static __always_inline void instead(struct __sk_buff *skb, __u32 at, __be32 was, __be32 is)
{
	__be32 there;

	if (!bpf_skb_load_bytes(skb, at, &there, 4) && there == was)
		bpf_skb_store_bytes(skb, at, &is, 4, 0);
}

/* Virtax answers for the names that a network's machines have, with the new addresses. The fork's programs know them by
 * the old ones, so that is what they are told. An address in an answer is: type A, class IN, a time, four bytes. */
#define NAMES_MOST 480

struct look {
	struct __sk_buff *skb;
	__u32 at;
};

static long record(__u32 i, struct look *look)
{
	struct {
		__be16 kind, class;
		__u8 time[4];
		__be16 length;
		__u8 is[4];
	} __attribute__((packed)) record;
	__u32 at = look->at + i, *index, was, is;
	struct peer *peer;

	if (bpf_skb_load_bytes(look->skb, at, &record, sizeof(record)))
		return 1;
	if (record.kind != bpf_htons(1) || record.class != bpf_htons(1) || record.length != bpf_htons(4))
		return 0;
	__builtin_memcpy(&is, record.is, 4);
	index = bpf_map_lookup_elem(&are, &is);
	peer = index ? bpf_map_lookup_elem(&peers, index) : 0;
	if (!peer)
		return 0;
	was = peer->was;
	bpf_skb_store_bytes(look->skb, at + 10, &was, 4, 0);
	/* The sum is over pairs of bytes, and this may begin in the middle of one. */
	if (at & 1) {
		is = (is & 0xff00ff) << 8 | (is >> 8 & 0xff00ff);
		was = (was & 0xff00ff) << 8 | (was >> 8 & 0xff00ff);
	}
	bpf_l4_csum_replace(look->skb, IP + 20 + 6, is, was, BPF_F_MARK_MANGLED_0 | 4);
	return 0;
}

static __always_inline bool between(struct __sk_buff *skb, struct ip *ip, __u16 from, __u16 to)
{
	__be16 ports[2];

	return ip->version == 0x45 && ip->protocol == 17 && !bpf_skb_load_bytes(skb, IP + 20, ports, 4) &&
	       ports[0] == bpf_htons(from) && ports[1] == bpf_htons(to);
}

SEC("classifier")
int from_the_machine(struct __sk_buff *skb)
{
	__u32 at = skb->ifindex, *index = bpf_map_lookup_elem(&taps, &at), *to;
	struct ethernet head;
	struct peer *own, *other;
	struct ip ip;

	if (!index)
		return TCX_NEXT;
	own = bpf_map_lookup_elem(&peers, index);
	if (!own || bpf_skb_load_bytes(skb, 0, &head, sizeof(head)))
		return TCX_NEXT;
	if (__builtin_memcmp(own->mac, head.from, 6))
		__builtin_memcpy(own->mac, head.from, 6);
	__sync_fetch_and_add(&own->sent, 1);
	if (head.kind == ETH_ARP)
		return answer(skb, own);
	if (head.kind != ETH_IP || bpf_skb_load_bytes(skb, IP, &ip, sizeof(ip)))
		return TCX_NEXT;
	if (own->settled == 1 && ip.from == own->was)
		own->settled = 2;
	if (between(skb, &ip, 68, 67)) {
		struct walk walk = { .skb = skb, .at = DHCP + DHCP_OPTIONS, .was = own->was, .is = own->is };

		/* Virtax does not look at the checksum of what it is asked. */
		instead(skb, DHCP + DHCP_CLIENT_IS, own->was, own->is);
		bpf_loop(64, option, &walk, 0);
		return TCX_NEXT;
	}
	to = bpf_map_lookup_elem(&were, &ip.to);
	if (!to) {
		to = bpf_map_lookup_elem(&are, &ip.to);
		if (!to) {
			/* To the world outside, or to Virtax. */
			if (ip.from != own->was)
				return TCX_NEXT;
			address(skb, &ip, __builtin_offsetof(struct ip, from), own->was, own->is);
			head.from[0] = 2;
			head.from[1] = 0;
			__builtin_memcpy(head.from + 2, &own->is, 4);
			bpf_skb_store_bytes(skb, 0, &head, sizeof(head), 0);
			return TCX_NEXT;
		}
	}
	other = bpf_map_lookup_elem(&peers, to);
	if (!other || (ip.from != own->was && ip.from != own->is))
		return TCX_DROP;
	if (other->there) {
		if (ip.from != own->is)
			address(skb, &ip, __builtin_offsetof(struct ip, from), own->was, own->is);
		if (ip.to != other->is)
			address(skb, &ip, __builtin_offsetof(struct ip, to), other->was, other->is);
		/* Virtax takes no other hardware address from this machine. */
		head.from[0] = 2;
		head.from[1] = 0;
		__builtin_memcpy(head.from + 2, &own->is, 4);
		bpf_skb_store_bytes(skb, 0, &head, sizeof(head), 0);
		return TCX_NEXT;
	}
	if (ip.from == own->is)
		address(skb, &ip, __builtin_offsetof(struct ip, from), own->is, own->was);
	if (ip.to != other->was)
		address(skb, &ip, __builtin_offsetof(struct ip, to), other->is, other->was);
	__builtin_memcpy(head.from, own->gateway, 6);
	__builtin_memcpy(head.to, other->mac, 6);
	bpf_skb_store_bytes(skb, 0, &head, sizeof(head), 0);
	if (other->tap && other->open && !other->holding)
		return bpf_redirect(other->tap, 0);
	held(skb, other, *to, *index);
	return TCX_DROP;
}

SEC("classifier")
int from_outside(struct __sk_buff *skb)
{
	__u32 at = skb->ifindex, by = skb->ingress_ifindex, *index = bpf_map_lookup_elem(&taps, &at), *from;
	struct peer *own, *other;
	struct ethernet head;
	struct ip ip;

	if (!index)
		return TCX_NEXT;
	own = bpf_map_lookup_elem(&peers, index);
	if (own && !by)
		own->filled = filled(skb);
	/* From another machine of the fork on this server: as it should be already. */
	if (by != at && bpf_map_lookup_elem(&taps, &by))
		return TCX_NEXT;
	if (!own || bpf_skb_load_bytes(skb, 0, &head, sizeof(head)) || head.kind != ETH_IP ||
	    bpf_skb_load_bytes(skb, IP, &ip, sizeof(ip)))
		return TCX_NEXT;
	from = by && by != at ? bpf_map_lookup_elem(&are, &ip.from) : 0;
	other = from && *from != *index ? bpf_map_lookup_elem(&peers, from) : 0;
	if (other && !other->tap) {
		/* From one on another server. */
		if (ip.to != own->is)
			return TCX_DROP;
		address(skb, &ip, __builtin_offsetof(struct ip, from), other->is, other->was);
		address(skb, &ip, __builtin_offsetof(struct ip, to), own->is, own->was);
		__builtin_memcpy(head.from, own->gateway, 6);
		__builtin_memcpy(head.to, own->mac, 6);
		bpf_skb_store_bytes(skb, 0, &head, sizeof(head), 0);
		if (own->open && !own->holding)
			return TCX_NEXT;
		held(skb, own, *index, *from);
		return TCX_DROP;
	}
	if (between(skb, &ip, 67, 68)) {
		/* Virtax's answer has no checksum but that of IP. */
		instead(skb, DHCP + DHCP_CLIENT_IS, own->is, own->was);
		instead(skb, DHCP + DHCP_YOU_ARE, own->is, own->was);
		own->settled = 1;
	} else if (!own->open) {
		return TCX_NEXT;
	}
	if (ip.to != own->is)
		return TCX_NEXT;
	address(skb, &ip, __builtin_offsetof(struct ip, to), own->is, own->was);
	bpf_skb_store_bytes(skb, 0, own->mac, 6, 0);
	if (ip.version == 0x45 && ip.protocol == 17 && !__builtin_memcmp(&ip.from, own->gateway + 2, 4)) {
		struct look look = { .skb = skb, .at = IP + 20 + 8 + 12 };
		__be16 port;

		if (!bpf_skb_load_bytes(skb, IP + 20, &port, 2) && port == bpf_htons(53))
			bpf_loop(NAMES_MOST, record, &look, 0);
	}
	return TCX_NEXT;
}
