// Delete a topic, create it again under the same name and produce to the new
// one, all at once from one JVM, for topic_recreate.sh: the gap between the
// deletion's answer and the new topic's first write is a few milliseconds, as
// for an application or a test fixture that recreates its topic. Run as a
// single-file program:
//   java -cp "$KAFKA_HOME/libs/*" RecreateTool.java <bootstrap> <topic> <partitions> <records per partition> <marker> [k=v,k=v] [replication factor]
// Each record's value is {"n":<i>,"p":<partition>,"message":"<marker> record <i>"}.
// Prints `deleted=<yes|no>`, `created=<NONE or the exception's class>`,
// `acked=<records acknowledged>` and `failed=<records refused>`.

import java.util.*;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.atomic.AtomicLong;
import org.apache.kafka.clients.admin.*;
import org.apache.kafka.clients.producer.*;
import org.apache.kafka.common.errors.UnknownTopicOrPartitionException;
import org.apache.kafka.common.serialization.StringSerializer;

public class RecreateTool {
    public static void main(String[] a) throws Exception {
        String bootstrap = a[0], topic = a[1], marker = a[4];
        int partitions = Integer.parseInt(a[2]);
        int perPartition = Integer.parseInt(a[3]);
        short rf = a.length > 6 ? Short.parseShort(a[6]) : 1;
        Map<String, String> configs = new LinkedHashMap<>();
        if (a.length > 5 && !a[5].isEmpty()) {
            for (String kv : a[5].split(",")) {
                int i = kv.indexOf('=');
                configs.put(kv.substring(0, i), kv.substring(i + 1));
            }
        }
        Properties ap = new Properties();
        ap.put("bootstrap.servers", bootstrap);
        Properties pp = new Properties();
        pp.put("bootstrap.servers", bootstrap);
        pp.put("acks", "all");
        pp.put("linger.ms", "5");
        pp.put("key.serializer", StringSerializer.class.getName());
        pp.put("value.serializer", StringSerializer.class.getName());
        // Open the producer first, so its first send follows the create at once.
        try (Admin admin = Admin.create(ap); KafkaProducer<String, String> producer = new KafkaProducer<>(pp)) {
            try {
                admin.deleteTopics(List.of(topic)).all().get();
                System.out.println("deleted=yes");
            } catch (ExecutionException e) {
                if (!(e.getCause() instanceof UnknownTopicOrPartitionException)) throw e;
                System.out.println("deleted=no");
            }
            try {
                admin.createTopics(List.of(new NewTopic(topic, partitions, rf).configs(configs))).all().get();
                System.out.println("created=NONE");
            } catch (ExecutionException e) {
                System.out.println("created=" + e.getCause().getClass().getSimpleName());
                System.exit(1);
            }
            AtomicLong acked = new AtomicLong(), failed = new AtomicLong();
            for (int i = 0; i < perPartition; i++) {
                for (int p = 0; p < partitions; p++) {
                    String v = String.format("{\"n\":%d,\"p\":%d,\"message\":\"%s record %d\"}", i, p, marker, i);
                    producer.send(new ProducerRecord<>(topic, p, null, v), (md, ex) -> {
                        if (ex == null) acked.incrementAndGet(); else failed.incrementAndGet();
                    });
                }
            }
            producer.flush();
            System.out.println("acked=" + acked.get());
            System.out.println("failed=" + failed.get());
        }
        System.exit(0);
    }
}
