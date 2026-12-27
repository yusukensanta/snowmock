import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.Date;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.SQLException;
import java.sql.Statement;
import java.sql.Time;
import java.sql.Types;
import java.util.ArrayList;
import java.util.List;
import java.util.Properties;
import java.util.zip.GZIPInputStream;
import net.snowflake.client.api.connection.DownloadStreamConfig;
import net.snowflake.client.api.connection.SnowflakeConnection;
import net.snowflake.client.api.connection.UploadStreamConfig;

/** What an application does with the JDBC driver. Started by run.sh. */
public class E2e {
  private interface Check {
    void run() throws Exception;
  }

  private static Statement statement;
  private static Path work;
  private static int failed;

  public static void main(String[] args) throws Exception {
    work = Path.of(args[1]);
    Properties options = new Properties();
    options.put("user", "tester");
    options.put("password", "any"); // snowmock accepts any
    options.put("account", "snowmock");
    options.put("ssl", "off");
    String url = "jdbc:snowflake://127.0.0.1:" + args[0] + "/";
    try (Connection connection = DriverManager.getConnection(url, options);
        Statement s = connection.createStatement()) {
      statement = s;
      check("login takes over AUTOCOMMIT", () -> same(true, connection.getAutoCommit()));
      check("autocommit off and rollback", () -> autocommit(connection));
      check("a prepared statement", () -> prepared(connection));
      check("DATE, TIME, BINARY and NULL binds", () -> dateBinds(connection));
      check("a large batch goes through a stage", () -> staged(connection, 65280 / 2));
      check("PUT, LIST, COPY and GET", E2e::transfers);
      check("PUT of a pattern", E2e::pattern);
      check("PUT of a file that is staged", E2e::staged);
      check("uploadStream and downloadStream", () -> streams(connection));
      check("error codes", E2e::errors);
    }
    Properties off = new Properties();
    off.putAll(options);
    off.put("AUTOCOMMIT", "false");
    try (Connection connection = DriverManager.getConnection(url, off)) {
      check("AUTOCOMMIT off at login", () -> same(false, connection.getAutoCommit()));
    }
    System.exit(failed == 0 ? 0 : 1);
  }

  private static void autocommit(Connection connection) throws SQLException {
    fresh("autocommit");
    connection.setAutoCommit(false);
    statement.execute("insert into t values (1, 'a')");
    connection.rollback();
    connection.setAutoCommit(true);
    same(List.of("0"), rows("select count(*) from t"));
  }

  /** From 65280 values on (#91). The driver sends them inline when the upload fails. */
  private static void staged(Connection connection, int count) throws SQLException {
    fresh("staged_binds");
    try (PreparedStatement insert = connection.prepareStatement("insert into t values (?, ?)")) {
      for (int i = 0; i < count; i++) {
        insert.setInt(1, i);
        insert.setString(2, i % 2 == 0 ? "a \"b\", \\" + i : null);
        insert.addBatch();
      }
      insert.executeBatch();
    }
    same(true, !rows("list @SYSTEM$BIND").isEmpty());
    List<String> expected = new ArrayList<>();
    for (int i = 0; i < count; i++) {
      expected.add(i + "|" + (i % 2 == 0 ? "a \"b\", \\" + i : null));
    }
    same(expected, rows("select * from t order by id"));
  }

  /** setTime sends the time of day in UTC, so getTime is what gives it back (#1013). */
  private static void dateBinds(Connection connection) throws SQLException {
    fresh("date_binds");
    statement.execute("create table b (d date, t time, b binary)");
    Date day = Date.valueOf("1969-12-31");
    Time time = Time.valueOf("03:04:05");
    try (PreparedStatement insert = connection.prepareStatement("insert into b values (?, ?, ?)")) {
      insert.setDate(1, day);
      insert.setTime(2, time);
      insert.setBytes(3, new byte[] {0, -1});
      insert.execute();
      insert.setNull(1, Types.DATE);
      insert.setNull(2, Types.TIME);
      insert.setNull(3, Types.BINARY);
      insert.execute();
    }
    try (ResultSet found = statement.executeQuery("select d, t, b from b order by d")) {
      same(true, found.next());
      same(day, found.getDate(1));
      same(time, found.getTime(2));
      same("00FF", found.getString(3));
      same(true, found.next());
      same(true, found.getDate(1) == null);
    }
  }

  private static void prepared(Connection connection) throws SQLException {
    fresh("prepared");
    try (PreparedStatement insert = connection.prepareStatement("insert into t values (?, ?)")) {
      for (int i = 1; i <= 3; i++) {
        insert.setInt(1, i);
        insert.setString(2, "n" + i);
        insert.addBatch();
      }
      insert.executeBatch();
    }
    same(List.of("1|n1", "2|n2", "3|n3"), rows("select * from t order by id"));
  }

  private static void transfers() throws Exception {
    fresh("transfers");
    Path file = write("in/a b.csv", "1,x\n2,y\n");
    List<String> put = rows("PUT 'file://" + file + "' @s/dir");
    same(1, put.size());
    same(true, put.get(0).startsWith("a b.csv|a b.csv.gz|8|"));
    same(true, put.get(0).contains("|UPLOADED|"));
    same(List.of("s/dir/a b.csv.gz"), first(rows("LIST @s")));
    statement.execute("COPY INTO t FROM @s");
    same(List.of("1|x", "2|y"), rows("select * from t order by id"));

    Path out = Files.createDirectories(work.resolve("out"));
    List<String> got = rows("GET @s/dir 'file://" + out + "'");
    same(1, got.size());
    same(true, got.get(0).contains("|DOWNLOADED|"));
    byte[] packed = Files.readAllBytes(out.resolve("a b.csv.gz"));
    try (var unpacked = new GZIPInputStream(new ByteArrayInputStream(packed))) {
      same("1,x\n2,y\n", new String(unpacked.readAllBytes(), StandardCharsets.UTF_8));
    }
  }

  private static void pattern() throws Exception {
    fresh("pattern");
    for (int i = 0; i < 5; i++) {
      write("many/part_" + i + ".csv", i + ",n" + i + "\n");
    }
    same(5, rows("PUT file://" + work.resolve("many") + "/part_*.csv @s").size());
    same(5, rows("LIST @s").size());
    statement.execute("COPY INTO t FROM @s");
    same(List.of("0|n0", "1|n1", "2|n2", "3|n3", "4|n4"), rows("select * from t order by id"));
    Path out = Files.createDirectories(work.resolve("many_out"));
    same(5, rows("GET @s file://" + out).size());
    try (var files = Files.list(out)) {
      same(5L, files.count());
    }
  }

  private static void staged() throws Exception {
    fresh("staged");
    String put = "PUT file://" + write("again.csv", "1,first\n") + " @s";
    rows(put);
    write("again.csv", "2,second\n");
    rows(put); // the file that is there stays, though the driver says UPLOADED
    statement.execute("COPY INTO t FROM @s");
    same(List.of("1|first"), rows("select * from t"));
    rows(put + " OVERWRITE = TRUE");
    statement.execute("COPY INTO t FROM @s");
    same(List.of("1|first", "2|second"), rows("select * from t order by id"));
  }

  private static void streams(Connection connection) throws Exception {
    fresh("streams");
    SnowflakeConnection snowflake = connection.unwrap(SnowflakeConnection.class);
    UploadStreamConfig plain = UploadStreamConfig.builder().setCompressData(false).build();
    // One name in two directories: neither upload may replace the other.
    for (String name : List.of("a/x.csv", "b/x.csv")) {
      var content = new ByteArrayInputStream(name.getBytes(StandardCharsets.UTF_8));
      snowflake.uploadStream("@s", name, content, plain);
    }
    same(List.of("s/a/x.csv", "s/b/x.csv"), first(rows("LIST @s")));
    DownloadStreamConfig asItIs = DownloadStreamConfig.builder().setDecompress(false).build();
    try (InputStream content = snowflake.downloadStream("@s", "a/x.csv", asItIs)) {
      same("a/x.csv", new String(content.readAllBytes(), StandardCharsets.UTF_8));
    }
  }

  private static void errors() throws SQLException {
    fresh("errors");
    SQLException missing = error("select * from no_such_table");
    same(2003, missing.getErrorCode());
    same("42S02", missing.getSQLState());
    SQLException unsupported = error("COPY INTO t FROM @s FILE_FORMAT = (TYPE = AVRO)");
    same(13, unsupported.getErrorCode());
    same("0A000", unsupported.getSQLState());
    same(true, unsupported.getMessage().contains("SNOWMOCK-0001: "));
  }

  private static void fresh(String name) throws SQLException {
    statement.execute("create or replace database jdbc_" + name);
    statement.execute("create stage s");
    statement.execute("create table t (id int, n varchar)");
  }

  private static Path write(String name, String content) throws Exception {
    Path file = work.resolve(name);
    Files.createDirectories(file.getParent());
    return Files.writeString(file, content);
  }

  /** The rows of a query, each as its values with | between them. */
  private static List<String> rows(String sql) throws SQLException {
    List<String> rows = new ArrayList<>();
    try (ResultSet result = statement.executeQuery(sql)) {
      int columns = result.getMetaData().getColumnCount();
      while (result.next()) {
        List<String> row = new ArrayList<>();
        for (int i = 1; i <= columns; i++) {
          row.add(result.getString(i));
        }
        rows.add(String.join("|", row));
      }
    }
    return rows;
  }

  private static List<String> first(List<String> rows) {
    return rows.stream().map(row -> row.split("\\|")[0]).toList();
  }

  private static SQLException error(String sql) {
    try {
      statement.execute(sql);
    } catch (SQLException e) {
      return e;
    }
    throw new AssertionError("no error: " + sql);
  }

  private static void same(Object expected, Object found) {
    if (!expected.equals(found)) {
      throw new AssertionError("expected " + expected + ", found " + found);
    }
  }

  private static void check(String name, Check check) {
    try {
      check.run();
      System.out.println("ok      " + name);
    } catch (Exception | AssertionError e) {
      failed++;
      System.out.println("FAILED  " + name);
      e.printStackTrace(System.out);
    }
  }
}
