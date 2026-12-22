// Writes to a PostgreSQL primary, and tells whether it and its replicas keep what they promise.
//
//	pgcheck ready PRIMARY REPLICAS                 do all replicas follow, and is there something to test yet?
//	pgcheck load  PRIMARY WRITERS NAME FILE        write until ended, noting in FILE what was acknowledged
//	pgcheck follows PRIMARY REPLICA... [SECONDS]   does every replica get what the primary writes now?
//	pgcheck kept  PRIMARY FILE                     is every acknowledged write still there?
//	pgcheck same  PRIMARY REPLICA...               do all of them hold the same rows?
//
// It ends with 0 for yes, 1 for no, and 2 when it cannot tell.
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

	"github.com/jackc/pgx/v5"
)

// The rests of the load: a write every so often from each writer.
const pause = 25 * time.Millisecond

// How long a client that was cut off waits before it comes back: a second or two, as is usual.
func backOff(random *rand.Rand) {
	time.Sleep(time.Second + time.Duration(random.Int63n(int64(time.Second))))
}

// A replica that comes no further for so long is stuck. One that is only late moves on, and is waited for. 25 s were too
// short: on a busy disk, a replica that has a few hundred MB to fetch can stand still for that long, and then go on.
const patience = 60 * time.Second

// But not for longer than this: then nobody can tell. The scenarios give a check 120 s.
const atMost = 110 * time.Second

func fail(code int, format string, args ...any) {
	fmt.Printf(format+"\n", args...)
	os.Exit(code)
}

// connect tries until it works or the time is up: a server that has just come back takes a moment.
func connect(address string, limit time.Duration) (*pgx.Conn, error) {
	config, err := pgx.ParseConfig("postgres://postgres@" + address + "/postgres?sslmode=disable&connect_timeout=2")
	if err != nil {
		return nil, err
	}
	for until := time.Now().Add(limit); ; time.Sleep(100 * time.Millisecond) {
		conn, err := pgx.ConnectConfig(context.Background(), config)
		if err == nil || time.Now().After(until) {
			return conn, err
		}
	}
}

func must(address string) *pgx.Conn {
	conn, err := connect(address, patience)
	if err != nil {
		fail(2, "%s does not answer: %v", address, err)
	}
	return conn
}

func ask[T any](conn *pgx.Conn, query string, args ...any) (answer T, err error) {
	limit, done := context.WithTimeout(context.Background(), 10*time.Second)
	defer done()
	err = conn.QueryRow(limit, query, args...).Scan(&answer)
	return answer, err
}

const table = `create table if not exists kept (writer text, count bigint, body text, primary key (writer, count))`

// A writer numbers its writes, and never writes a number again: a write whose answer never came may be there or not.
//
// Now and then a write also puts an event into the log for other systems to read, as an outbox does. Such an event is
// one long record, and a long record is what a crash can cut in two at the end of a segment.
func load(primary string, writers int, name, file string) {
	note, err := read(file)
	if err != nil {
		note = map[string]int64{}
	}
	var lock sync.Mutex
	life := rand.Int63()
	for writer := range writers {
		own := fmt.Sprintf("%s/%x/%d", name, life, writer)
		go func() {
			random := rand.New(rand.NewSource(time.Now().UnixNano() + int64(writer)))
			var conn *pgx.Conn
			for count := int64(1); ; time.Sleep(pause) {
				if conn == nil {
					fresh, err := connect(primary, 0)
					if err != nil {
						backOff(random)
						continue
					}
					conn = fresh
				}
				limit, done := context.WithTimeout(context.Background(), 5*time.Second)
				err := pgx.BeginFunc(limit, conn, func(tx pgx.Tx) error {
					if count%12 == 0 {
						const event = `select pg_logical_emit_message(true, 'outbox', repeat('e', $1))`
						if _, err := tx.Exec(limit, event, random.Intn(2_000_000)); err != nil {
							return err
						}
					}
					body := strings.Repeat("b", random.Intn(500))
					_, err := tx.Exec(limit, `insert into kept values ($1, $2, $3)`, own, count, body)
					return err
				})
				done()
				if err == nil {
					// What is acknowledged is a stretch from 1 on; a writer that was refused begins a new one.
					lock.Lock()
					note[own] = count
					lock.Unlock()
					count++
					continue
				}
				_ = conn.Close(context.Background())
				conn = nil
				backOff(random)
				own, count = fmt.Sprintf("%s/%x/%d", name, random.Int63(), writer), 1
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

func read(file string) (note map[string]int64, err error) {
	text, err := os.ReadFile(file)
	if err == nil {
		err = json.Unmarshal(text, &note)
	}
	return note, err
}

// follow waits until a replica has replayed the primary's log up to a position, for as long as it moves on. If it does not
// come there, it answers why, and whether the replica had stopped.
func follow(replica, position string, limit time.Duration) (stopped bool, why string) {
	at, has := "nowhere: it does not answer", ""
	began := time.Now()
	moved := began
	for ; time.Since(moved) < limit; time.Sleep(100 * time.Millisecond) {
		if time.Since(began) > max(limit, atMost) {
			return false, fmt.Sprintf("%s is late, but moves on: it is at %s", replica, at)
		}
		conn, err := connect(replica, 0)
		if err != nil {
			continue
		}
		there, err := ask[bool](conn, `select pg_last_wal_replay_lsn() >= $1::text::pg_lsn`, position)
		now, err2 := ask[string](conn, `select pg_last_wal_replay_lsn()::text`)
		// How much of the log is there already tells a replica that gets nothing from one that does not apply what it has.
		has, _ = ask[string](conn, `select format(', with the log up to %s there and %s', pg_last_wal_receive_lsn(),
			coalesce((select 'its receiver ' || status from pg_stat_wal_receiver), 'no receiver'))`)
		_ = conn.Close(context.Background())
		if err == nil && there {
			return false, ""
		}
		if err2 == nil && now != at {
			at, moved = now, time.Now()
		}
	}
	return true, fmt.Sprintf("%s has stood still at %s for %v%s", replica, at, limit, has)
}

// mark writes a row now, and answers the log's position after it. It does not wait for a replica to have it.
func mark(primary *pgx.Conn) string {
	ctx := context.Background()
	_, err := primary.Exec(ctx, `set synchronous_commit = local`)
	if err == nil {
		_, err = primary.Exec(ctx, `insert into kept values ('mark', $1, '')`, time.Now().UnixNano())
	}
	if err != nil {
		fail(2, "the primary takes no write: %v", err)
	}
	position, err := ask[string](primary, `select pg_current_wal_lsn()::text`)
	if err != nil {
		fail(2, "the primary does not say where its log ends: %v", err)
	}
	return position
}

func follows(primary string, replicas []string, limit time.Duration) string {
	position := mark(must(primary))
	code, whys := 0, make([]string, len(replicas))
	var all sync.WaitGroup
	var lock sync.Mutex
	for i, replica := range replicas {
		all.Go(func() {
			stopped, why := follow(replica, position, limit)
			lock.Lock()
			defer lock.Unlock()
			whys[i] = why
			if stopped {
				code = 1
			} else if why != "" && code == 0 {
				code = 2
			}
		})
	}
	all.Wait()
	if code != 0 {
		fail(code, "the primary has written up to %s, but %s", position, strings.Join(compact(whys), " and "))
	}
	return position
}

func compact(all []string) (some []string) {
	for _, one := range all {
		if one != "" {
			some = append(some, one)
		}
	}
	return some
}

func kept(primary, file string) {
	note, err := read(file)
	if err != nil {
		fail(2, "cannot read what was acknowledged: %v", err)
	}
	conn := must(primary)
	acknowledged, missing := int64(0), []string{}
	for writer, last := range note {
		there, err := ask[int64](conn, `select count(*) from kept where writer = $1 and count <= $2`, writer, last)
		if err != nil {
			fail(2, "cannot read: %v", err)
		}
		acknowledged += last
		if there != last {
			missing = append(missing, fmt.Sprintf("%d of %d of %s", last-there, last, writer))
		}
	}
	if len(missing) > 0 {
		fail(1, "acknowledged writes are gone: %s", strings.Join(missing, ", "))
	}
	if acknowledged == 0 {
		fail(2, "no write was acknowledged, so there is nothing to check")
	}
	fail(0, "all %d acknowledged writes are there", acknowledged)
}

func same(primary string, replicas []string) {
	follows(primary, replicas, patience)
	const rows = `select count(*) || ' rows, ' || coalesce(sum(hashtext(kept::text)::bigint), 0) from kept`
	var first string
	for i, address := range append([]string{primary}, replicas...) {
		conn := must(address)
		// From the table itself, not from its index.
		_, _ = conn.Exec(context.Background(), `set enable_indexscan = off; set enable_indexonlyscan = off`)
		has, err := ask[string](conn, rows)
		if err != nil {
			fail(2, "cannot read %s: %v", address, err)
		}
		if i == 0 {
			first = has
		} else if has != first {
			fail(1, "%s has %s, but the primary %s", address, has, first)
		}
	}
	fail(0, "all have the same %s", first)
}

func ready(primary string, replicas int) {
	conn, err := connect(primary, 0)
	if err != nil {
		fail(1, "not yet: %v", err)
	}
	if _, err = conn.Exec(context.Background(), `set synchronous_commit = local; `+table); err != nil {
		fail(1, "not yet: %v", err)
	}
	following, err := ask[int](conn, `select count(*) from pg_stat_replication where state = 'streaming'`)
	rows, err2 := ask[int](conn, `select count(*) from (select 1 from kept limit 100) as first`)
	if err = errors.Join(err, err2); err != nil {
		fail(1, "not yet: %v", err)
	}
	if following < replicas || rows < 100 {
		fail(1, "not yet: %d replicas follow, and there are %d rows", following, rows)
	}
	fail(0, "%d replicas follow", following)
}

func main() {
	args := os.Args[1:]
	switch {
	case len(args) == 3 && args[0] == "ready":
		replicas, _ := strconv.Atoi(args[2])
		ready(args[1], replicas)
	case len(args) == 5 && args[0] == "load":
		writers, _ := strconv.Atoi(args[2])
		load(args[1], writers, args[3], args[4])
	case len(args) >= 3 && args[0] == "follows":
		replicas, limit := args[2:], patience
		if seconds, err := strconv.Atoi(replicas[len(replicas)-1]); err == nil {
			replicas, limit = replicas[:len(replicas)-1], time.Duration(seconds)*time.Second
		}
		position := follows(args[1], replicas, limit)
		fail(0, "every replica has the log up to %s", position)
	case len(args) == 3 && args[0] == "kept":
		kept(args[1], args[2])
	case len(args) >= 3 && args[0] == "same":
		same(args[1], args[2:])
	default:
		fail(2, "see the top of main.go for how to use this")
	}
}
