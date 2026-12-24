// etcdcheck writes to an etcd cluster, and afterwards says whether it kept its promises.
//
//	etcdcheck load  ENDPOINTS WRITERS NAME FILE   write until ended, noting in FILE what etcd has acknowledged
//	etcdcheck defrag ENDPOINT PAUSE               defragment one member over and over, PAUSE (such as 300ms) apart
//	etcdcheck same  ENDPOINTS                     do all members hold the same data?
//	etcdcheck kept  ENDPOINTS FILE                is every acknowledged write still there?
//
// It exits with 0 when the promise was kept, 1 when it was broken, and 2 when it could not tell.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/rand"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"

	clientv3 "go.etcd.io/etcd/client/v3"
)

const (
	keys    = 2000
	patient = 15 * time.Second
	pause   = 10 * time.Millisecond
)

func fail(code int, format string, args ...any) {
	fmt.Printf(format+"\n", args...)
	os.Exit(code)
}

func connect(endpoints ...string) *clientv3.Client {
	for started := time.Now(); ; {
		client, err := clientv3.New(clientv3.Config{Endpoints: endpoints, DialTimeout: 2 * time.Second})
		if err == nil {
			return client
		}
		// It only gives up when the machine itself stood still for longer than the timeout.
		if time.Since(started) > 2*patient {
			fail(2, "cannot connect to %v: %v", endpoints, err)
		}
	}
}

func within(limit time.Duration, do func(context.Context) error) error {
	ctx, cancel := context.WithTimeout(context.Background(), limit)
	defer cancel()
	return do(ctx)
}

// load has each writer use one member. Most writes go to random keys. Every tenth goes to a key of its own, which must
// be there for good once etcd has acknowledged it. Never to a key used before: a write whose answer never came may still
// take effect much later, over newer ones, and etcd is right to let it.
func load(endpoints []string, writers int, name, file string) {
	// What an earlier life of this program was told still holds.
	note, err := read(file)
	if err != nil {
		note = map[string][]int64{}
	}
	var lock sync.Mutex
	life := rand.Int63()
	for writer := range writers {
		client := connect(endpoints[writer%len(endpoints)])
		own := fmt.Sprintf("kept/%s/%x/%d/", name, life, writer)
		go func() {
			random := rand.New(rand.NewSource(time.Now().UnixNano() + int64(writer)))
			padding := strings.Repeat("v", 64)
			for count := int64(1); ; count++ {
				key, value := fmt.Sprintf("k%d", random.Intn(keys)), padding+strconv.Itoa(random.Int())
				checked := count%10 == 0
				if checked {
					key, value = own+strconv.FormatInt(count, 10), ""
				}
				err := within(2*time.Second, func(ctx context.Context) error {
					_, err := client.Put(ctx, key, value)
					return err
				})
				if err == nil && checked {
					lock.Lock()
					note[own] = append(note[own], count)
					lock.Unlock()
				}
				// Paced, so that many clusters share a host without starving each other.
				time.Sleep(pause)
			}
		}()
	}
	for ; ; time.Sleep(100 * time.Millisecond) {
		lock.Lock()
		text, _ := json.Marshal(note)
		lock.Unlock()
		_ = write(file, text)
	}
}

// write puts the note in place whole, and on the disk, so that it outlives a power cut.
func write(file string, text []byte) error {
	next, err := os.Create(file + ".new")
	if err != nil {
		return err
	}
	_, err = next.Write(text)
	if err = errors.Join(err, next.Sync(), next.Close()); err != nil {
		return err
	}
	return os.Rename(file+".new", file)
}

func read(file string) (note map[string][]int64, err error) {
	text, err := os.ReadFile(file)
	if err == nil {
		err = json.Unmarshal(text, &note)
	}
	return note, err
}

// defrag is maintenance as an operator would do it, only far more often.
func defrag(endpoint string, pause time.Duration) {
	client := connect(endpoint)
	for {
		// It fails while the member is down, which is no concern of this program.
		_ = within(10*time.Second, func(ctx context.Context) error {
			_, err := client.Defragment(ctx, endpoint)
			return err
		})
		time.Sleep(pause)
	}
}

type state struct {
	Applied  uint64
	Revision int64
	Hash     uint32
}

func stateOf(client *clientv3.Client, endpoint string) (is state, err error) {
	err = within(2*time.Second, func(ctx context.Context) error {
		status, err := client.Status(ctx, endpoint)
		if err != nil {
			return err
		}
		hash, err := client.HashKV(ctx, endpoint, 0)
		if err != nil {
			return err
		}
		is = state{status.RaftAppliedIndex, status.Header.Revision, hash.Hash}
		return nil
	})
	return is, err
}

// same waits until all members have applied the same log, twice in a row, and then compares what it made of them.
func same(endpoints []string) {
	clients := make([]*clientv3.Client, len(endpoints))
	for i, endpoint := range endpoints {
		clients[i] = connect(endpoint)
	}
	var last string
	var before []state
	for until := time.Now().Add(patient); time.Now().Before(until); time.Sleep(150 * time.Millisecond) {
		now := make([]state, len(endpoints))
		settled := true
		for i, endpoint := range endpoints {
			var err error
			if now[i], err = stateOf(clients[i], endpoint); err != nil {
				last, settled = fmt.Sprintf("%s: %v", endpoint, err), false
				break
			}
			settled = settled && now[i].Applied == now[0].Applied
		}
		steady := settled && before != nil && before[0].Applied == now[0].Applied
		if before = nil; settled {
			before = now
		}
		if !steady {
			continue
		}
		for _, one := range now {
			if one.Revision != now[0].Revision || one.Hash != now[0].Hash {
				var says []string
				for i, one := range now {
					says = append(says, fmt.Sprintf("member %d revision %d hash %08x", i+1, one.Revision, one.Hash))
				}
				fail(1, "members differ at the same applied index %d: %s", now[0].Applied, strings.Join(says, ", "))
			}
		}
		fail(0, "all members agree at applied index %d, revision %d", now[0].Applied, now[0].Revision)
	}
	fail(2, "the members never settled: %s", last)
}

func kept(endpoints []string, file string) {
	note, err := read(file)
	if err != nil {
		fail(2, "nothing to go by is noted here: %v", err)
	}
	client := connect(endpoints...)
	acknowledged, missing := 0, []string{}
	for own, counts := range note {
		var answer *clientv3.GetResponse
		for until := time.Now().Add(patient); ; time.Sleep(150 * time.Millisecond) {
			err := within(2*time.Second, func(ctx context.Context) (err error) {
				answer, err = client.Get(ctx, own, clientv3.WithPrefix(), clientv3.WithKeysOnly())
				return err
			})
			if err == nil {
				break
			}
			if time.Now().After(until) {
				fail(2, "cannot read %s: %v", own, err)
			}
		}
		there := make(map[string]bool, len(answer.Kvs))
		for _, found := range answer.Kvs {
			there[string(found.Key)] = true
		}
		for _, count := range counts {
			acknowledged++
			if key := own + strconv.FormatInt(count, 10); !there[key] {
				missing = append(missing, key)
			}
		}
	}
	if len(missing) > 0 {
		fail(1, "%d of %d acknowledged writes are gone, such as %s", len(missing), acknowledged, missing[0])
	}
	if acknowledged == 0 {
		fail(2, "no write was acknowledged, so there is nothing to check")
	}
	fail(0, "all %d acknowledged writes are there", acknowledged)
}

func main() {
	args := os.Args[1:]
	if len(args) < 2 {
		fail(2, "usage: etcdcheck load ENDPOINTS WRITERS NAME FILE | defrag ENDPOINT PAUSE | same ENDPOINTS | kept ENDPOINTS FILE")
	}
	endpoints := strings.Split(args[1], ",")
	switch {
	case args[0] == "load" && len(args) == 5:
		writers, err := strconv.Atoi(args[2])
		if err != nil {
			fail(2, "%q is not a number of writers", args[2])
		}
		load(endpoints, writers, args[3], args[4])
	case args[0] == "defrag" && len(args) == 3:
		pause, err := time.ParseDuration(args[2])
		if err != nil {
			fail(2, "%q is not a time", args[2])
		}
		defrag(endpoints[0], pause)
	case args[0] == "same":
		same(endpoints)
	case args[0] == "kept" && len(args) == 3:
		kept(endpoints, args[2])
	default:
		fail(2, "unknown command %v", args)
	}
}
