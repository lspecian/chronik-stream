// What a consumer is given of a partition, and a transaction held open until
// told to end, for txn_derived_stores.sh. Run as a single-file program:
//   java -cp "$KAFKA_HOME/libs/*" TxnViewTool.java <command> <bootstrap> ...
// Every command prints `key=value` lines the script compares.

import java.nio.file.*;
import java.time.Duration;
import java.util.*;
import org.apache.kafka.clients.consumer.*;
import org.apache.kafka.clients.producer.*;
import org.apache.kafka.common.*;
import org.apache.kafka.common.serialization.*;

public class TxnViewTool {
    static String bootstrap;

    public static void main(String[] a) throws Exception {
        bootstrap = a[1];
        switch (a[0]) {
            case "offsets" -> offsets(a[2], a[3].equals("committed"));
            case "held" -> held(a[2], a[3], Integer.parseInt(a[4]), a[5], a[6], a[7]);
            default -> throw new IllegalArgumentException(a[0]);
        }
        System.exit(0);
    }

    // The offsets a consumer of partition 0 is given from the start, in
    // order, and how many records by the first letter of the key.
    static void offsets(String topic, boolean committedOnly) {
        Properties p = new Properties();
        p.put("bootstrap.servers", bootstrap);
        p.put("enable.auto.commit", "false");
        p.put("isolation.level", committedOnly ? "read_committed" : "read_uncommitted");
        p.put("key.deserializer", StringDeserializer.class.getName());
        p.put("value.deserializer", StringDeserializer.class.getName());
        var offsets = new ArrayList<String>();
        var byPrefix = new TreeMap<String, Integer>();
        try (var c = new KafkaConsumer<String, String>(p)) {
            var tp = new TopicPartition(topic, 0);
            c.assign(List.of(tp));
            c.seekToBeginning(List.of(tp));
            long end = c.endOffsets(List.of(tp)).get(tp);
            long deadline = System.currentTimeMillis() + 120000;
            while (System.currentTimeMillis() < deadline && c.position(tp) < end) {
                for (var r : c.poll(Duration.ofMillis(500))) {
                    offsets.add(Long.toString(r.offset()));
                    byPrefix.merge(r.key().substring(0, 1), 1, Integer::sum);
                }
            }
        }
        var line = new StringBuilder();
        byPrefix.forEach((k, v) -> line.append(k).append(v).append(' '));
        System.out.println("count=" + offsets.size());
        System.out.println("read=" + line.toString().trim());
        System.out.println("offsets=" + String.join(",", offsets));
    }

    // One transaction of `n` records keyed `<prefix><i>` on partition 0, left
    // open until the file `gate` exists, then committed or aborted. The file
    // `<gate>.sent` appears once the records are written.
    static void held(String topic, String tid, int n, String prefix, String end, String gate) throws Exception {
        Properties p = new Properties();
        p.put("bootstrap.servers", bootstrap);
        p.put("transactional.id", tid);
        p.put("transaction.timeout.ms", 300000);
        p.put("key.serializer", StringSerializer.class.getName());
        p.put("value.serializer", StringSerializer.class.getName());
        try (var producer = new KafkaProducer<String, String>(p)) {
            producer.initTransactions();
            producer.beginTransaction();
            for (int i = 0; i < n; i++) producer.send(new ProducerRecord<>(topic, 0, prefix + i, "{\"k\":\"" + prefix + i + "\"}"));
            producer.flush();
            Files.createFile(Path.of(gate + ".sent"));
            long deadline = System.currentTimeMillis() + 280000;
            while (!Files.exists(Path.of(gate)) && System.currentTimeMillis() < deadline) Thread.sleep(100);
            switch (end) {
                case "commit" -> producer.commitTransaction();
                case "abort" -> producer.abortTransaction();
                default -> throw new IllegalArgumentException(end);
            }
        }
        System.out.println("ended=" + end);
    }
}
