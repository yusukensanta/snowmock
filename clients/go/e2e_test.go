// Package e2e runs the unmodified official Snowflake Go driver against
// snowmock (#480).
//
// The binary is taken from SNOWMOCK_BIN, or target/debug/snowmock at the repo
// root (build it first with `cargo build -p snowmock-server`).
package e2e

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/snowflakedb/gosnowflake/v2"
)

var port int

func TestMain(m *testing.M) {
	code, err := withServer(m.Run)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		code = 1
	}
	os.Exit(code)
}

func withServer(run func() int) (int, error) {
	bin := os.Getenv("SNOWMOCK_BIN")
	if bin == "" {
		bin = "../../target/debug/snowmock"
	}
	free, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return 0, err
	}
	port = free.Addr().(*net.TCPAddr).Port
	if err := free.Close(); err != nil {
		return 0, err
	}
	server := exec.Command(bin, "--host", "127.0.0.1", "--port", fmt.Sprint(port))
	server.Env = append(os.Environ(), "SNOWMOCK_LOG=warn")
	server.Stdout, server.Stderr = os.Stdout, os.Stderr
	if err := server.Start(); err != nil {
		return 0, err
	}
	defer func() {
		_ = server.Process.Kill()
		_ = server.Wait()
	}()
	for range 100 {
		if res, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/healthz", port)); err == nil {
			_ = res.Body.Close()
			return run(), nil
		}
		time.Sleep(100 * time.Millisecond)
	}
	return 0, errors.New("snowmock did not become healthy")
}

// connect gives one connection in a database of its own, with the stage S and
// the table T.
func connect(t *testing.T) *sql.Conn {
	t.Helper()
	// snowmock accepts any password.
	dsn := fmt.Sprintf("tester:any@127.0.0.1:%d/?account=snowmock&protocol=http&loginTimeout=10", port)
	db, err := sql.Open("snowflake", dsn)
	check(t, err)
	t.Cleanup(func() { _ = db.Close() })
	conn, err := db.Conn(context.Background())
	check(t, err)
	t.Cleanup(func() { _ = conn.Close() })
	query(t, conn, "create or replace database go_"+strings.ToLower(t.Name()))
	query(t, conn, "create stage s")
	query(t, conn, "create table t (id int, n varchar)")
	return conn
}

func check(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

// query gives the rows of a statement, each as its values with | between them.
func query(t *testing.T, conn *sql.Conn, text string) []string {
	t.Helper()
	rows, err := conn.QueryContext(context.Background(), text)
	if err != nil {
		t.Fatalf("%s: %v", text, err)
	}
	defer func() { _ = rows.Close() }()
	columns, err := rows.Columns()
	check(t, err)
	var found []string
	for rows.Next() {
		values := make([]sql.NullString, len(columns))
		into := make([]any, len(columns))
		for i := range values {
			into[i] = &values[i]
		}
		check(t, rows.Scan(into...))
		row := make([]string, len(columns))
		for i, value := range values {
			row[i] = value.String
		}
		found = append(found, strings.Join(row, "|"))
	}
	check(t, rows.Err())
	return found
}

// staged gives the names of the files in the stage S, in order.
func staged(t *testing.T, conn *sql.Conn) []string {
	t.Helper()
	var names []string
	for _, row := range query(t, conn, "LIST @s") {
		names = append(names, strings.Split(row, "|")[0])
	}
	slices.Sort(names)
	return names
}

func write(t *testing.T, dir, name, content string) string {
	t.Helper()
	path := filepath.Join(dir, name)
	check(t, os.WriteFile(path, []byte(content), 0o600))
	return path
}

func same(t *testing.T, found, expected []string) {
	t.Helper()
	if !slices.Equal(found, expected) {
		t.Fatalf("found %q, expected %q", found, expected)
	}
}

func TestPutCopyAndGet(t *testing.T) {
	conn, dir := connect(t), t.TempDir()
	put := query(t, conn, "PUT 'file://"+write(t, dir, "a b.csv", "1,x\n2,y\n")+"' @s/dir")
	if len(put) != 1 || !strings.Contains(put[0], "|UPLOADED|") {
		t.Fatalf("%q", put)
	}
	same(t, staged(t, conn), []string{"s/dir/a b.csv.gz"})
	query(t, conn, "COPY INTO t FROM @s")
	same(t, query(t, conn, "select * from t order by id"), []string{"1|x", "2|y"})

	plain := write(t, dir, "plain.csv", "3,z\n")
	query(t, conn, "PUT file://"+plain+" @s/plain AUTO_COMPRESS = FALSE")
	out := t.TempDir()
	got := query(t, conn, "GET @s/plain file://"+out)
	if len(got) != 1 || !strings.Contains(got[0], "|DOWNLOADED|") {
		t.Fatalf("%q", got)
	}
	content, err := os.ReadFile(filepath.Join(out, "plain.csv"))
	check(t, err)
	same(t, []string{string(content)}, []string{"3,z\n"})
}

// The driver asks for a URL by the pattern and the file's name in one.
func TestPutOfPatterns(t *testing.T) {
	conn, dir := connect(t), t.TempDir()
	for i, name := range []string{"part_0.csv", "part_1.csv", "part_2.csv", "part_3[1].csv"} {
		write(t, dir, name, fmt.Sprintf("%d,n\n", i))
	}
	all := []string{"s/part_0.csv.gz", "s/part_1.csv.gz", "s/part_2.csv.gz", "s/part_3[1].csv.gz"}
	for pattern, expected := range map[string][]string{
		"part_*.csv":    all,
		"*.csv":         all,
		"*":             all,
		"part_?.csv":    all[:3],
		"part_[01].csv": all[:2],
		"*_*.csv":       all,
		"part\\_*.csv":  all,
		"part\\_0.csv":  all[:1],
		"*\\_1.csv":     all[1:2],
	} {
		query(t, conn, "REMOVE @s")
		query(t, conn, "PUT 'file://"+dir+"/"+pattern+"' @s")
		if found := staged(t, conn); !slices.Equal(found, expected) {
			t.Errorf("%s: found %q, expected %q", pattern, found, expected)
		}
	}
	// Names of their own with a wildcard, as wget makes them, stay apart.
	pages := t.TempDir()
	write(t, pages, "index.html?page=2", "")
	write(t, pages, "about.html?page=2", "")
	query(t, conn, "REMOVE @s")
	query(t, conn, "PUT 'file://"+pages+"/*' @s")
	same(t, staged(t, conn), []string{"s/about.html?page=2.gz", "s/index.html?page=2.gz"})

	query(t, conn, "REMOVE @s")
	query(t, conn, "PUT file://"+dir+"/part_*.csv @s")
	query(t, conn, "COPY INTO t FROM @s")
	same(t, query(t, conn, "select id from t order by id"), []string{"0", "1", "2", "3"})
}

func TestPutOfAFileThatIsStaged(t *testing.T) {
	conn, dir := connect(t), t.TempDir()
	put := "PUT file://" + write(t, dir, "a.csv", "1,first\n") + " @s"
	query(t, conn, put)
	write(t, dir, "a.csv", "2,second\n")
	query(t, conn, put) // the file stays, though the driver says UPLOADED
	query(t, conn, "COPY INTO t FROM @s")
	same(t, query(t, conn, "select * from t"), []string{"1|first"})
	query(t, conn, put+" OVERWRITE = TRUE")
	query(t, conn, "COPY INTO t FROM @s")
	same(t, query(t, conn, "select * from t order by id"), []string{"1|first", "2|second"})
}

func TestStreams(t *testing.T) {
	conn := connect(t)
	ctx := context.Background()
	check(t, conn.Raw(func(x any) error {
		driver := x.(gosnowflake.SnowflakeConnection)
		for _, prefix := range []string{"a", "b"} {
			config := gosnowflake.UploadStreamConfig{
				DestPrefix: prefix, Compression: gosnowflake.CompressionNone,
			}
			err := driver.UploadStreamWithConfig(ctx, "@s", "x[1].csv", strings.NewReader(prefix), config)
			if err != nil {
				return err
			}
		}
		stream, err := driver.DownloadStream(ctx, "@s", "b/x[1].csv")
		if err != nil {
			return err
		}
		content, err := io.ReadAll(stream)
		if err == nil && string(content) != "b" {
			err = fmt.Errorf("downloaded %q", content)
		}
		return err
	}))
	same(t, staged(t, conn), []string{"s/a/x[1].csv", "s/b/x[1].csv"})
}

func TestErrors(t *testing.T) {
	conn := connect(t)
	for text, expected := range map[string]struct {
		number         int
		state, message string
	}{
		"select * from no_such_table": {2003, "42S02", "NO_SUCH_TABLE"},
		"COPY INTO t FROM @s FILE_FORMAT = (TYPE = AVRO)": {
			13, "0A000", "SNOWMOCK-0001: ",
		},
	} {
		_, err := conn.ExecContext(context.Background(), text)
		var failed *gosnowflake.SnowflakeError
		if !errors.As(err, &failed) {
			t.Fatalf("%s: %v", text, err)
		}
		if failed.Number != expected.number || failed.SQLState != expected.state ||
			!strings.Contains(failed.Message, expected.message) {
			t.Errorf("%s: %d %s %s", text, failed.Number, failed.SQLState, failed.Message)
		}
	}
}

// From 65280 values on the driver uploads array binds (#91). It doesn't send
// them with the statement when the upload fails.
func TestLargeArrayBinds(t *testing.T) {
	conn := connect(t)
	ids, names := make([]int, 65280/2), make([]string, 65280/2)
	expected := make([]string, len(ids))
	for i := range ids {
		ids[i], names[i] = i, fmt.Sprintf(`a "b", \%d`, i)
		expected[i] = fmt.Sprintf("%d|%s", i, names[i])
	}
	idArray, err := gosnowflake.Array(&ids)
	check(t, err)
	nameArray, err := gosnowflake.Array(&names)
	check(t, err)
	_, err = conn.ExecContext(context.Background(), "insert into t values (?, ?)", idArray, nameArray)
	check(t, err)
	if files := query(t, conn, "LIST @SYSTEM$BIND"); len(files) != 1 {
		t.Fatalf("%q", files)
	}
	same(t, query(t, conn, "select * from t order by id"), expected)
}

// Go sends a DATE with its time of day, and a nil as TEXT (#1013).
func TestDateTimeAndBinaryBinds(t *testing.T) {
	conn := connect(t)
	ctx := context.Background()
	_, err := conn.ExecContext(ctx, "create table b (d date, t time, b binary)")
	check(t, err)
	day := time.Date(1969, 12, 31, 13, 0, 0, 0, time.UTC)
	clock := time.Date(1, 1, 1, 3, 4, 5, 500000000, time.UTC)
	insert := "insert into b values (?, ?, ?)"
	_, err = conn.ExecContext(ctx, insert,
		gosnowflake.DataTypeDate, day, gosnowflake.DataTypeTime, clock, gosnowflake.DataTypeBinary, []byte{0, 255})
	check(t, err)
	_, err = conn.ExecContext(ctx, insert, nil, nil, nil)
	check(t, err)
	found := query(t, conn, "select d::varchar, to_varchar(t, 'HH24:MI:SS.FF1'), hex_encode(b) from b order by d")
	if len(found) != 2 || found[0] != "1969-12-31|03:04:05.5|00FF" {
		t.Fatalf("%q", found)
	}
}
