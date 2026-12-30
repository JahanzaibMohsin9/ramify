/* SPDX-License-Identifier: GPL-2.0-only
 * What the programs need of the kernel. Fields are found by the running kernel's own BTF, not by these offsets. */
#pragma once
#include <linux/bpf.h>
#include <linux/pkt_cls.h>
#include <stdbool.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_endian.h>
#include <bpf/bpf_core_read.h>

#define KERNEL __attribute__((preserve_access_index))

struct ptr_ring {
	int consumer_head;
	int size;
	void **queue;
} KERNEL;
struct tun_file {
	struct ptr_ring tx_ring;
} KERNEL;
struct tun_struct {
	struct tun_file *tfiles[256];
	unsigned int numqueues;
} KERNEL;
struct net_device {
	unsigned char priv[0];
} KERNEL;
struct skb_shared_info {
	unsigned short gso_size;
	unsigned int gso_type;
} KERNEL;
struct sk_buff {
	struct net_device *dev;
	unsigned int end;
	unsigned char *head;
	unsigned char *data;
	__u8 ip_summed : 2;
	__u16 csum_start;
	__u16 csum_offset;
	__u32 mark;
} KERNEL;

#define CHECKSUM_PARTIAL 3
#define SKB_GSO_TCPV4 (1 << 0)
#define SKB_GSO_TCP_ECN (1 << 2)
#define SKB_GSO_TCPV6 (1 << 4)
#define SKB_GSO_UDP_L4 (1 << 17)

/* The header that a tap and a packet socket take a packet with: virtio's, without its number of buffers. */
struct offload {
	__u8 flags, gso_type;
	__u16 hdr_len, gso_size, csum_start, csum_offset;
};

/* A frame as it lies in the ring to the user: this, then its bytes. */
struct frame {
	__u32 kind, to, from, number;
	__u64 at;
	__u32 len;
	struct offload offload;
	__u16 pad;
};

_Static_assert(sizeof(struct frame) == 40, "src/wire.rs reads it");

#define CHUNK 2048
#define MOST_CHUNKS 33

static __always_inline void offloads(struct __sk_buff *ctx, struct offload *into)
{
	struct sk_buff *skb = (struct sk_buff *)ctx;
	unsigned char *head = BPF_CORE_READ(skb, head), *data = BPF_CORE_READ(skb, data);
	struct skb_shared_info *shared = (void *)(head + BPF_CORE_READ(skb, end));
	__u32 type = BPF_CORE_READ(shared, gso_type);

	__builtin_memset(into, 0, sizeof(*into));
	if (BPF_CORE_READ_BITFIELD_PROBED(skb, ip_summed) == CHECKSUM_PARTIAL) {
		into->flags = 1;
		into->csum_start = BPF_CORE_READ(skb, csum_start) - (__u16)(data - head);
		into->csum_offset = BPF_CORE_READ(skb, csum_offset);
	} else {
		into->flags = 2;
	}
	into->gso_size = BPF_CORE_READ(shared, gso_size);
	if (!into->gso_size)
		return;
	if (type & SKB_GSO_TCPV4)
		into->gso_type = 1;
	else if (type & SKB_GSO_TCPV6)
		into->gso_type = 4;
	else if (type & SKB_GSO_UDP_L4)
		into->gso_type = 5;
	if (type & SKB_GSO_TCP_ECN)
		into->gso_type |= 0x80;
	/* The headers are those up to the checksum's, and TCP's own after it: the reader fills in what is left. */
	into->hdr_len = into->csum_start;
}

/* Copies a whole frame into the ring. False when there is no room: then nothing is there of it. */
static __always_inline bool copied(struct __sk_buff *ctx, void *ring, __u32 kind, __u32 to, __u32 from, __u32 number,
				   __u64 at)
{
	__u32 len = ctx->len, chunks = (len + CHUNK - 1) / CHUNK, i;
	struct bpf_dynptr into;
	struct frame head = { .kind = kind, .to = to, .from = from, .number = number, .at = at, .len = len };

	if (!chunks || chunks > MOST_CHUNKS)
		return false;
	offloads(ctx, &head.offload);
	if (bpf_ringbuf_reserve_dynptr(ring, sizeof(head) + chunks * CHUNK, 0, &into)) {
		bpf_ringbuf_discard_dynptr(&into, 0);
		return false;
	}
	bpf_dynptr_write(&into, 0, &head, sizeof(head), 0);
	for (i = 0; i < MOST_CHUNKS; i++) {
		__u32 left = len - i * CHUNK;
		void *part;

		if (i >= chunks)
			break;
		part = bpf_dynptr_data(&into, sizeof(head) + i * CHUNK, CHUNK);
		if (!part)
			break;
		if (left >= CHUNK) {
			if (bpf_skb_load_bytes(ctx, i * CHUNK, part, CHUNK))
				break;
		} else {
			left &= CHUNK - 1;
			if (left && bpf_skb_load_bytes(ctx, i * CHUNK, part, left))
				break;
			i = MOST_CHUNKS + 1;
			break;
		}
	}
	if (i < MOST_CHUNKS && i != chunks) {
		bpf_ringbuf_discard_dynptr(&into, 0);
		return false;
	}
	bpf_ringbuf_submit_dynptr(&into, 0);
	return true;
}
