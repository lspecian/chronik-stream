// Topic config requests with the stock Java AdminClient, for
// unknown_topic_configs.sh (kafka-topics.sh refuses names Kafka does not
// define before it sends anything). Run as a single-file program:
//   java -cp "$KAFKA_HOME/libs/*" ConfigTool.java <command> <bootstrap> ...
// Every command prints `error=<NONE or the exception's class>` and, on an
// error, `message=<its message>`.

import java.util.*;
import java.util.concurrent.ExecutionException;
import org.apache.kafka.clients.admin.*;
import org.apache.kafka.common.config.ConfigResource;

public class ConfigTool {
    public static void main(String[] a) throws Exception {
        Properties p = new Properties();
        p.put("bootstrap.servers", a[1]);
        try (Admin admin = Admin.create(p)) {
            switch (a[0]) {
                // create <bootstrap> <topic> <k=v,k=v>
                case "create" -> report(() -> admin.createTopics(List.of(
                        new NewTopic(a[2], 1, (short) 1).configs(pairs(a[3])))).all().get());
                // alter <bootstrap> <topic> <k=v,k=v>: the legacy AlterConfigs (replaces every config)
                case "alter" -> report(() -> {
                    List<ConfigEntry> entries = new ArrayList<>();
                    pairs(a[3]).forEach((k, v) -> entries.add(new ConfigEntry(k, v)));
                    @SuppressWarnings("deprecation")
                    var result = admin.alterConfigs(Map.of(
                            new ConfigResource(ConfigResource.Type.TOPIC, a[2]), new Config(entries)));
                    result.all().get();
                });
                default -> throw new IllegalArgumentException(a[0]);
            }
        }
        System.exit(0);
    }

    static Map<String, String> pairs(String s) {
        Map<String, String> m = new LinkedHashMap<>();
        for (String kv : s.split(",")) {
            int i = kv.indexOf('=');
            m.put(kv.substring(0, i), kv.substring(i + 1));
        }
        return m;
    }

    interface Call { void run() throws Exception; }

    static void report(Call c) throws Exception {
        try {
            c.run();
            System.out.println("error=NONE");
        } catch (ExecutionException e) {
            System.out.println("error=" + e.getCause().getClass().getSimpleName());
            System.out.println("message=" + e.getCause().getMessage());
        }
    }
}
