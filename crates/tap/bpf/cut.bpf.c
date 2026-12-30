/* SPDX-License-Identifier: GPL-2.0-only
 *
 * A consistent cut through machines that keep running, after Chandy and Lamport (1985) and Lai and Yang (1987).
 *
 * Every machine is captured by Virtax on its own, and none waits for another. A packet belongs to one side of the cut:
 * that which its sender was on when it sent it. No mark goes on the wire for that. A machine's sending stops and starts
 * with two calls of its monitor to vhost-net, and between them it is captured. So its side changes there, when nothing
 * of it is under way, and whoever delivers its packets on this server reads it.
 *
 *   - sent before, not yet received: under way at the cut. Kept, for the forks get it again.
 *   - sent after, and the receiver is not captured yet: from the future. Held back until it is.
 *   - what was received at the cut is told by the tap's own queue: what still lies in it was not.
 */
#include "kernel.h"

char LICENSE[] SEC("license") = "GPL";

#define MEMBERS 64
#define QUEUES 64
#define RING 1024
#define VHOST_NET_SET_BACKEND 0x4008af30

enum { KEPT = 1, HELD = 2, STOPPED = 3, LEFT = 4, GOES_ON = 5 };

struct member {
	__u32 pairs;		/* how many pairs of queues its card has */
	__u32 after;		/* 1 from the instant that it was captured in */
	__u32 receive_down, send_down;
	__u32 looked;		/* its queues were read */
	__u32 numbers;		/* the packets given to it since the capture began */
	__u32 holding;		/* packets for it wait with the user */
	__u32 lost;		/* packets that found no room here: the capture is void */
	__u64 deaf_at;		/* from then on it received nothing */
	__u64 tun;
	__u64 packets, bytes;	/* what was kept, to be measured */
	__u32 filled;		/* what waited in its queue when the user last gave it a packet */
	__u32 unused;
};

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, MEMBERS);
	__uint(map_flags, BPF_F_MMAPABLE);
	__type(key, __u32);
	__type(value, struct member);
} members SEC(".maps");
/* A tap's index, and a monitor's process, to its member. */
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, MEMBERS);
	__type(key, __u32);
	__type(value, __u32);
} taps SEC(".maps"), monitors SEC(".maps");
struct call {
	__u32 member, queue;
	__s32 file;
};
struct {
	__uint(type, BPF_MAP_TYPE_HASH);
	__uint(max_entries, 1024);
	__type(key, __u32);
	__type(value, struct call);
} calls SEC(".maps");
struct {
	__uint(type, BPF_MAP_TYPE_RINGBUF);
	__uint(max_entries, 256 << 20);
} out SEC(".maps");

/* The packets left in one queue, by their numbers, oldest first. */
struct left {
	__u32 kind, member, queue, count, size;
	__u32 numbers[RING];
};
struct word {
	__u32 kind, member;
	__u64 at;
};

static __always_inline void say(__u32 kind, __u32 member, __u64 at)
{
	struct word word = { .kind = kind, .member = member, .at = at };

	bpf_ringbuf_output(&out, &word, sizeof(word), 0);
}

SEC("classifier")
int to_the_machine(struct __sk_buff *skb)
{
	__u32 at = skb->ifindex, by = skb->ingress_ifindex, number;
	__u32 *to = bpf_map_lookup_elem(&taps, &at), *from = bpf_map_lookup_elem(&taps, &by);
	struct member *receiver, *sender;
	bool before, open;
	__u64 now;

	/* What does not come from a member is no message of the cluster, and passes as ever. */
	if (!to)
		return TCX_NEXT;
	receiver = bpf_map_lookup_elem(&members, to);
	if (receiver && !by)
		receiver->filled = filled(skb);
	if (!from)
		return TCX_NEXT;
	sender = bpf_map_lookup_elem(&members, from);
	if (!receiver || !sender)
		return TCX_NEXT;
	if (!receiver->tun)
		receiver->tun = tun_of(skb);
	before = !sender->after;
	/* While a machine is stopped its queues would run over, so what is for it waits here instead. Then the first
	 * that waited goes first. */
	open = before && !receiver->deaf_at ? true : receiver->looked && !receiver->holding;
	/* Read last: a packet of a time after it went deaf was surely not received. */
	now = bpf_ktime_get_ns();
	if (before) {
		number = __sync_fetch_and_add(&receiver->numbers, 1) + 1;
		skb->mark = number;
		__sync_fetch_and_add(&receiver->packets, 1);
		__sync_fetch_and_add(&receiver->bytes, skb->len);
		if (open) {
			if (!copied(skb, &out, KEPT, *to, *from, number, now))
				__sync_fetch_and_add(&receiver->lost, 1);
			return TCX_NEXT;
		}
	} else {
		if (open)
			return TCX_NEXT;
		number = 0;
	}
	__sync_fetch_and_add(&receiver->holding, 1);
	if (copied(skb, &out, HELD, *to, *from, number, now))
		return TCX_DROP;
	__sync_fetch_and_sub(&receiver->holding, 1);
	__sync_fetch_and_add(&receiver->lost, 1);
	return TCX_DROP;
}

struct {
	__uint(type, BPF_MAP_TYPE_ARRAY);
	__uint(max_entries, MEMBERS);
	__type(key, __u32);
	__type(value, struct left);
} looks SEC(".maps");
struct look {
	__u64 tun;
	void **slots;
	__u32 member, head;
};

static long slot(__u32 i, struct look *look)
{
	struct left *left = bpf_map_lookup_elem(&looks, &look->member);
	struct sk_buff *skb = 0;
	__u32 place = look->head + i;

	if (!left || i >= RING || i >= left->size)
		return 1;
	if (place >= left->size)
		place -= left->size;
	if (bpf_probe_read_kernel(&skb, sizeof(skb), look->slots + place) || !skb)
		return 1;
	left->numbers[i] = BPF_CORE_READ(skb, mark);
	left->count = i + 1;
	return 0;
}

/* Reads what lies in one queue of a tap whose reader is stopped. */
static long queue_of(__u32 queue, struct look *look)
{
	struct left *left = bpf_map_lookup_elem(&looks, &look->member);
	struct tun_file *file = 0;
	struct ptr_ring *ring;

	if (!left)
		return 1;
	bpf_probe_read_kernel(&file, sizeof(file),
			      (void *)(look->tun + bpf_core_field_offset(struct tun_struct, tfiles) + queue * 8));
	if (!file)
		return 0;
	ring = &file->tx_ring;
	look->head = BPF_CORE_READ(ring, consumer_head);
	look->slots = BPF_CORE_READ(ring, queue);
	left->kind = LEFT;
	left->member = look->member;
	left->queue = queue;
	left->size = BPF_CORE_READ(ring, size);
	left->count = 0;
	bpf_loop(RING, slot, look, 0);
	if (bpf_ringbuf_output(&out, left, sizeof(*left), 0)) {
		struct member *member = bpf_map_lookup_elem(&members, &look->member);

		if (member)
			__sync_fetch_and_add(&member->lost, 1);
	}
	return 0;
}

struct enters {
	__u64 common;
	__s64 number;
	__u64 file, command, argument;
};
struct leaves {
	__u64 common;
	__s64 number, answer;
};

SEC("tracepoint/syscalls/sys_enter_ioctl")
int asked(struct enters *ctx)
{
	__u64 id = bpf_get_current_pid_tgid();
	__u32 process = id >> 32, thread = id, *index;
	struct { __u32 queue; __s32 file; } said;
	struct member *member;
	struct call call = {};

	if (ctx->command != VHOST_NET_SET_BACKEND)
		return 0;
	index = bpf_map_lookup_elem(&monitors, &process);
	if (!index || bpf_probe_read_user(&said, sizeof(said), (void *)ctx->argument))
		return 0;
	member = bpf_map_lookup_elem(&members, index);
	if (!member)
		return 0;
	/* It is about to receive again. Nobody has read its queues since it stopped, some tens of milliseconds ago, so
	 * whatever was given to it before that has arrived in them by now. */
	if (said.file >= 0 && member->after && !member->looked) {
		struct look look = { .tun = member->tun, .member = *index };

		member->looked = 1;
		if (look.tun)
			bpf_loop(member->pairs < QUEUES ? member->pairs : QUEUES, queue_of, &look, 0);
		say(GOES_ON, *index, bpf_ktime_get_ns());
	}
	call.member = *index;
	call.queue = said.queue;
	call.file = said.file;
	bpf_map_update_elem(&calls, &thread, &call, BPF_ANY);
	return 0;
}

SEC("tracepoint/syscalls/sys_exit_ioctl")
int answered(struct leaves *ctx)
{
	__u32 thread = bpf_get_current_pid_tgid();
	struct call *call = bpf_map_lookup_elem(&calls, &thread);
	struct member *member;
	__u32 index;
	__u64 now;

	if (!call)
		return 0;
	index = call->member;
	member = bpf_map_lookup_elem(&members, &index);
	if (member && ctx->answer == 0 && call->file < 0 && !member->after) {
		now = bpf_ktime_get_ns();
		if (call->queue == 0 && ++member->receive_down == member->pairs)
			member->deaf_at = now;
		if (call->queue == 1 && ++member->send_down == member->pairs) {
			/* The call has waited for whatever was being sent. From here on it is after the cut. */
			member->after = 1;
			say(STOPPED, index, now);
		}
	}
	bpf_map_delete_elem(&calls, &thread);
	return 0;
}
