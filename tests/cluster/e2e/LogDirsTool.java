// What DescribeLogDirs answers, through the Java AdminClient (log_dirs_real_sizes.sh).
//
//   java -cp "$KAFKA_HOME/libs/*" LogDirsTool.java <bootstrap>
//
// Prints, for every broker and log directory:
//   DIR <broker> <path> <total bytes> <usable bytes>      (-1 when not reported)
//   PART <broker> <topic>-<partition> <size> <offset lag>
import java.util.*;
import java.util.stream.*;
import org.apache.kafka.clients.admin.*;

public class LogDirsTool {
    public static void main(String[] args) throws Exception {
        Properties p = new Properties();
        p.put("bootstrap.servers", args[0]);
        p.put("request.timeout.ms", "20000");
        try (Admin admin = Admin.create(p)) {
            List<Integer> brokers = admin.describeCluster().nodes().get().stream()
                .map(n -> n.id()).sorted().collect(Collectors.toList());
            Map<Integer, Map<String, LogDirDescription>> all =
                admin.describeLogDirs(brokers).allDescriptions().get();
            for (int b : brokers) {
                for (Map.Entry<String, LogDirDescription> d : new TreeMap<>(all.getOrDefault(b, Map.of())).entrySet()) {
                    LogDirDescription desc = d.getValue();
                    System.out.println("DIR " + b + " " + d.getKey() + " "
                        + desc.totalBytes().orElse(-1) + " " + desc.usableBytes().orElse(-1));
                    desc.replicaInfos().entrySet().stream()
                        .sorted(Comparator.comparing(e -> e.getKey().toString()))
                        .forEach(e -> System.out.println("PART " + b + " " + e.getKey() + " "
                            + e.getValue().size() + " " + e.getValue().offsetLag()));
                }
            }
        }
    }
}
