import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.OutputStreamWriter;
import java.io.PrintWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.concurrent.TimeUnit;

/** Bounded JDK 11+ fixture for the opt-in Rust live smoke test. */
public final class SmokeStreams {
  public static void main(String[] args) throws Exception {
    boolean childMode = Arrays.asList(args).contains("--child");
    boolean spawnChild = Arrays.asList(args).contains("--spawn-child");
    int duration = 60;
    for (String arg : args) {
      if (arg.startsWith("--duration=")) {
        duration = Integer.parseInt(arg.substring("--duration=".length()));
      } else if (!arg.equals("--child") && !arg.equals("--spawn-child")) {
        throw new IllegalArgumentException("Unknown argument: " + arg);
      }
    }
    if (duration < 1 || duration > 60 || (childMode && spawnChild)) {
      throw new IllegalArgumentException("duration must be 1..60; a child cannot spawn children");
    }
    // Also exit if a broken pipe reader leaves a writer blocked inside println.
    final int lifetimeSeconds = duration;
    Thread expiry = new Thread(() -> {
      try {
        Thread.sleep(TimeUnit.SECONDS.toMillis(lifetimeSeconds));
      } catch (InterruptedException interrupted) {
        return;
      }
      Runtime.getRuntime().halt(0);
    }, "smoke-expiry");
    expiry.setDaemon(true);
    expiry.start();

    // Explicit writers keep both pipes UTF-8 even on a Windows JDK with a GBK default.
    PrintWriter stdout = new PrintWriter(new OutputStreamWriter(
        new FileOutputStream(FileDescriptor.out), StandardCharsets.UTF_8), true);
    PrintWriter stderr = new PrintWriter(new OutputStreamWriter(
        new FileOutputStream(FileDescriptor.err), StandardCharsets.UTF_8), true);
    long pid = ProcessHandle.current().pid();
    stdout.println("SMOKE_CWD=" + System.getProperty("user.dir"));
    stdout.println("SMOKE_PID=" + pid);

    Process child = null;
    try {
      if (spawnChild) {
        Path java = Path.of(System.getProperty("java.home"), "bin", "java.exe");
        child = new ProcessBuilder(java.toString(), "-cp",
            System.getProperty("java.class.path"), SmokeStreams.class.getName(),
            "--child", "--duration=" + duration)
            .redirectOutput(ProcessBuilder.Redirect.DISCARD)
            .redirectError(ProcessBuilder.Redirect.DISCARD)
            .start();
        stdout.println("SMOKE_CHILD_PID=" + child.pid());
      }
      long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(duration * 1000L - 250);
      Thread out = new Thread(() -> emit(stdout, "SMOKE_STDOUT", "中文标准输出", pid, deadline));
      Thread err = new Thread(() -> emit(stderr, "SMOKE_STDERR", "中文错误输出", pid, deadline));
      out.start();
      err.start();
      out.join();
      err.join();
    } finally {
      if (child != null && child.isAlive()) {
        child.destroy();
        if (!child.waitFor(2, TimeUnit.SECONDS)) {
          child.destroyForcibly();
          child.waitFor(2, TimeUnit.SECONDS);
        }
      }
      stdout.flush();
      stderr.flush();
    }
  }

  private static void emit(PrintWriter writer, String stream, String message, long pid, long deadline) {
    long sequence = 0;
    while (System.nanoTime() < deadline) {
      writer.println(stream + " pid=" + pid + " " + message + " seq=" + sequence++);
      try {
        Thread.sleep(150);
      } catch (InterruptedException interrupted) {
        Thread.currentThread().interrupt();
        return;
      }
    }
  }
}
