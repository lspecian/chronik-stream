// Transaction and idempotence checks with the stock Java client, for
// txn_eos.sh, txn_eos_cluster.sh, txn_aborted_after_archive.sh and
// idem_producer_failover.sh. Run as a single-file program:
//   java -cp "$KAFKA_HOME/libs/*" TxnTool.java <command> <bootstrap> ...
// Every command prints `key=value` lines the scripts compare.

import java.time.Duration;
import java.util.*;
import org.apache.kafka.clients.admin.*;
import org.apache.kafka.clients.consumer.*;
import org.apache.kafka.clients.producer.*;
import org.apache.kafka.common.*;
import org.apache.kafka.common.errors.*;
import org.apache.kafka.common.serialization.*;

public class TxnTool {
    static String bootstrap;

    public static void main(String[] a) throws Exception {
        bootstrap = a[1];
        switch (a[0]) {
            case "offsets" -> offsets(a[2], a[3], a[4]);
            case "timeout" -> timeout(a[2], a[3], Integer.parseInt(a[4]), Integer.parseInt(a[5]));
            case "reinit" -> reinit(a[2], a[3]);
            case "copy" -> copy(a[2], a[3], a[4], a[5], Long.parseLong(a[6]));
            case "count" -> count(a[2]);
            case "txn" -> txn(a[2], a[3], Integer.parseInt(a[4]), a[5], a[6], Integer.parseInt(a[7]));
            case "read" -> read(a[2], a[3].equals("committed"));
            case "idem" -> idem(a[2], Long.parseLong(a[3]));
            case "initpid" -> initPid();
            case "seqsend" -> seqSend(a[2], Integer.parseInt(a[3]), Long.parseLong(a[4]), Short.parseShort(a[5]), Integer.parseInt(a[6]), Integer.parseInt(a[7]));
            case "leader" -> System.out.println("leader=" + leaderOf(a[2], Integer.parseInt(a[3])).id());
            default -> throw new IllegalArgumentException(a[0]);
        }
        System.exit(0);
    }

    static KafkaProducer<String, String> producer(String tid, int timeoutMs) {
        Properties p = new Properties();
        p.put("bootstrap.servers", bootstrap);
        p.put("transactional.id", tid);
        p.put("transaction.timeout.ms", timeoutMs);
        p.put("key.serializer", StringSerializer.class.getName());
        p.put("value.serializer", StringSerializer.class.getName());
        p.put("delivery.timeout.ms", 120000);
        p.put("max.block.ms", 120000);
        return new KafkaProducer<>(p);
    }

    static KafkaConsumer<String, String> consumer(String group, boolean committedOnly) {
        Properties p = new Properties();
        p.put("bootstrap.servers", bootstrap);
        if (group != null) p.put("group.id", group);
        p.put("enable.auto.commit", "false");
        p.put("auto.offset.reset", "earliest");
        p.put("isolation.level", committedOnly ? "read_committed" : "read_uncommitted");
        p.put("key.deserializer", StringDeserializer.class.getName());
        p.put("value.deserializer", StringDeserializer.class.getName());
        // Small transactions, so a test can fail a node in the middle of a copy.
        p.put("max.poll.records", System.getenv().getOrDefault("TXN_MAX_POLL_RECORDS", "500"));
        return new KafkaConsumer<>(p);
    }

    static String committed(String group, String topic) throws Exception {
        try (Admin admin = Admin.create(Map.of("bootstrap.servers", bootstrap))) {
            var m = admin.listConsumerGroupOffsets(group).partitionsToOffsetAndMetadata().get();
            var o = m.get(new TopicPartition(topic, 0));
            return o == null ? "none" : Long.toString(o.offset());
        }
    }

    static String error(Throwable e) {
        while (e.getCause() != null && !(e instanceof ApiException)) e = e.getCause();
        return e.getClass().getSimpleName();
    }

    // Offsets sent in an aborted transaction must not be committed; in a
    // committed one they must.
    static void offsets(String in, String group, String tid) throws Exception {
        var meta = new ConsumerGroupMetadata(group);
        try (var p = producer(tid, 60000)) {
            p.initTransactions();
            p.beginTransaction();
            p.send(new ProducerRecord<>(in + "-out", "k", "aborted")).get();
            p.sendOffsetsToTransaction(Map.of(new TopicPartition(in, 0), new OffsetAndMetadata(50)), meta);
            p.abortTransaction();
            System.out.println("after-abort=" + committed(group, in));
            p.beginTransaction();
            p.send(new ProducerRecord<>(in + "-out", "k", "committed")).get();
            p.sendOffsetsToTransaction(Map.of(new TopicPartition(in, 0), new OffsetAndMetadata(70)), meta);
            System.out.println("before-commit=" + committed(group, in));
            p.commitTransaction();
            System.out.println("after-commit=" + committed(group, in));
        }
    }

    // A transaction left open past its timeout must be aborted by the broker:
    // read_committed readers move past it, and its producer is fenced.
    static void timeout(String out, String tid, int timeoutMs, int waitMs) throws Exception {
        try (var p = producer(tid, timeoutMs)) {
            p.initTransactions();
            p.beginTransaction();
            for (int i = 0; i < 5; i++) p.send(new ProducerRecord<>(out, "k", "open-" + i));
            p.flush();
            reportOpen(out);
            Thread.sleep(waitMs);
            report(out);
            String late;
            try {
                p.commitTransaction();
                late = "ok";
            } catch (Exception e) {
                late = error(e);
            }
            System.out.println("late-commit=" + late);
        }
        System.out.println("committed-records=" + readAll(out).size());
    }

    // A new producer with the same transactional id aborts the previous
    // session's open transaction, and the old producer is fenced.
    static void reinit(String out, String tid) throws Exception {
        var p1 = producer(tid, 60000);
        p1.initTransactions();
        p1.beginTransaction();
        for (int i = 0; i < 5; i++) p1.send(new ProducerRecord<>(out, "k", "first-" + i));
        p1.flush();
        try (var p2 = producer(tid, 60000)) {
            p2.initTransactions();
            p2.beginTransaction();
            for (int i = 0; i < 3; i++) p2.send(new ProducerRecord<>(out, "k", "second-" + i));
            p2.commitTransaction();
        }
        String zombie;
        try {
            p1.commitTransaction();
            zombie = "ok";
        } catch (Exception e) {
            zombie = error(e);
        }
        System.out.println("zombie-commit=" + zombie);
        p1.close(Duration.ofSeconds(5));
        report(out);
        var values = readAll(out);
        System.out.println("committed-records=" + values.size());
        System.out.println("first-session-records=" + values.stream().filter(v -> v.startsWith("first-")).count());
    }

    // Last stable offset against log end, as read_committed and
    // read_uncommitted consumers see them.
    static void report(String topic) {
        var tp = new TopicPartition(topic, 0);
        try (var c = consumer(null, true); var u = consumer(null, false)) {
            long lso = c.endOffsets(List.of(tp)).get(tp);
            long end = u.endOffsets(List.of(tp)).get(tp);
            System.out.println("lso-at-end=" + (lso == end ? "yes" : "no (" + lso + " < " + end + ")"));
        }
    }

    /** While a transaction is open, read_committed must stop below it. */
    static void reportOpen(String topic) {
        var tp = new TopicPartition(topic, 0);
        try (var c = consumer(null, true); var u = consumer(null, false)) {
            long lso = c.endOffsets(List.of(tp)).get(tp);
            long end = u.endOffsets(List.of(tp)).get(tp);
            System.out.println("lso-while-open=" + (lso < end ? "held" : "no (" + lso + " = " + end + ")"));
        }
    }

    static List<String> readAll(String topic) {
        var tp = new TopicPartition(topic, 0);
        var values = new ArrayList<String>();
        try (var c = consumer(null, true)) {
            c.assign(List.of(tp));
            c.seekToBeginning(List.of(tp));
            long end = c.endOffsets(List.of(tp)).get(tp);
            long deadline = System.currentTimeMillis() + 30000;
            while (c.position(tp) < end && System.currentTimeMillis() < deadline) {
                for (var r : c.poll(Duration.ofMillis(500))) values.add(r.value());
            }
        }
        return values;
    }

    // Exactly-once copy: read `in` (read_committed, group), write `out`, and
    // commit the consumed offsets in the same transaction. On any error the
    // transaction is aborted and the consumer rewinds to the committed
    // offsets, as Kafka Streams does. Runs until `total` records are
    // committed as consumed.
    /** Pause between a copy's transactions (TXN_PAUSE_MS), to pace it. */
    static final long PAUSE_MS = Long.parseLong(System.getenv().getOrDefault("TXN_PAUSE_MS", "0"));

    static void copy(String in, String out, String group, String tid, long total) throws Exception {
        var c = consumer(group, true);
        var p = producer(tid, 30000);
        c.subscribe(List.of(in));
        p.initTransactions();
        long done = 0, aborts = 0;
        long deadline = System.currentTimeMillis() + 600000;
        while (done < total && System.currentTimeMillis() < deadline) {
            var records = c.poll(Duration.ofMillis(500));
            if (records.isEmpty()) continue;
            try {
                p.beginTransaction();
                var next = new HashMap<TopicPartition, OffsetAndMetadata>();
                for (var r : records) {
                    p.send(new ProducerRecord<>(out, r.partition(), r.key(), r.value()));
                    next.put(new TopicPartition(r.topic(), r.partition()), new OffsetAndMetadata(r.offset() + 1));
                }
                p.sendOffsetsToTransaction(next, c.groupMetadata());
                commitRetrying(p);
                done += records.count();
                if (done / 1000 != (done - records.count()) / 1000) System.out.println("progress=" + done);
                Thread.sleep(PAUSE_MS);
            } catch (ProducerFencedException | InvalidProducerEpochException | FencedInstanceIdException e) {
                System.out.println("fenced=" + error(e));
                break;
            } catch (Exception e) {
                aborts++;
                System.out.println("abort=" + error(e));
                try {
                    p.abortTransaction();
                } catch (Exception ignored) {
                }
                rewind(c);
            }
        }
        System.out.println("copied=" + done);
        System.out.println("aborts=" + aborts);
        p.close(Duration.ofSeconds(10));
        c.close(Duration.ofSeconds(10));
    }

    /**
     * A commit that timed out (the coordinator moved) must be retried, not
     * aborted: its outcome is unknown, and the retry learns it.
     */
    static void commitRetrying(KafkaProducer<String, String> p) {
        for (int attempt = 1; ; attempt++) {
            try {
                p.commitTransaction();
                return;
            } catch (org.apache.kafka.common.errors.TimeoutException e) {
                System.out.println("commit-timeout=" + attempt);
                if (attempt == 20) throw e;
            }
        }
    }

    static void rewind(KafkaConsumer<String, String> c) {
        Map<TopicPartition, OffsetAndMetadata> committed;
        for (int attempt = 1; ; attempt++) {
            try {
                committed = c.committed(c.assignment(), Duration.ofSeconds(30));
                break;
            } catch (org.apache.kafka.common.errors.TimeoutException e) {
                System.out.println("rewind-timeout=" + attempt);
                if (attempt == 10) throw e;
            }
        }
        for (var tp : c.assignment()) {
            var o = committed.get(tp);
            if (o == null) c.seekToBeginning(List.of(tp));
            else c.seek(tp, o.offset());
        }
    }

    // An idempotent producer (no transactions) sends values 1..total, paced
    // so a test can fail brokers mid-send. Every send is retried by the
    // client until delivery.timeout; prints progress=, then acked= and the
    // errors by kind (a lost or refused record shows here).
    static void idem(String topic, long total) throws Exception {
        Properties p = new Properties();
        p.put("bootstrap.servers", bootstrap);
        p.put("enable.idempotence", "true");
        p.put("acks", "all");
        p.put("max.in.flight.requests.per.connection", "5");
        p.put("linger.ms", "5");
        p.put("batch.size", "4096");
        p.put("delivery.timeout.ms", "180000");
        p.put("request.timeout.ms", "10000");
        p.put("max.block.ms", "180000");
        p.put("key.serializer", StringSerializer.class.getName());
        p.put("value.serializer", StringSerializer.class.getName());
        long pause = Long.parseLong(System.getenv().getOrDefault("IDEM_PAUSE_EVERY_MS", "10"));
        var acked = new java.util.concurrent.atomic.AtomicLong();
        var errors = new java.util.concurrent.ConcurrentHashMap<String, Long>();
        try (var prod = new KafkaProducer<String, String>(p)) {
            for (long i = 1; i <= total; i++) {
                prod.send(new org.apache.kafka.clients.producer.ProducerRecord<>(topic, Long.toString(i), "v-" + i), (m, e) -> {
                    if (e == null) acked.incrementAndGet(); else errors.merge(error(e), 1L, Long::sum);
                });
                if (i % 100 == 0) { System.out.println("progress=" + i); System.out.flush(); Thread.sleep(pause); }
            }
            prod.flush();
        }
        System.out.println("acked=" + acked.get());
        errors.forEach((k, v) -> System.out.println("error=" + k + ":" + v));
    }

    // Raw requests, for a resend the stock producer does not make on demand:
    // one batch of an idempotent producer with a chosen sequence, sent to
    // whichever broker leads the partition now.
    static org.apache.kafka.common.requests.AbstractResponse raw(Node node, org.apache.kafka.common.requests.AbstractRequest req) throws Exception {
        var header = new org.apache.kafka.common.requests.RequestHeader(req.apiKey(), req.version(), "txn-tool", 1);
        java.nio.ByteBuffer out = req.serializeWithHeader(header);
        try (var s = new java.net.Socket(node.host(), node.port())) {
            s.setSoTimeout(60000);
            var os = new java.io.DataOutputStream(s.getOutputStream());
            os.writeInt(out.remaining());
            os.write(out.array(), out.arrayOffset() + out.position(), out.remaining());
            os.flush();
            var is = new java.io.DataInputStream(s.getInputStream());
            byte[] body = new byte[is.readInt()];
            is.readFully(body);
            return org.apache.kafka.common.requests.AbstractResponse.parseResponse(java.nio.ByteBuffer.wrap(body), header);
        }
    }

    static Node leaderOf(String topic, int partition) throws Exception {
        long deadline = System.currentTimeMillis() + 60000;
        while (true) {
            try (Admin admin = Admin.create(Map.of("bootstrap.servers", bootstrap))) {
                var d = admin.describeTopics(List.of(topic)).allTopicNames().get().get(topic);
                var l = d.partitions().get(partition).leader();
                if (l != null && !l.isEmpty()) return l;
            } catch (Exception e) {
                if (System.currentTimeMillis() > deadline) throw e;
            }
            if (System.currentTimeMillis() > deadline) throw new IllegalStateException("no leader for " + topic + "-" + partition);
            Thread.sleep(500);
        }
    }

    static void initPid() throws Exception {
        var req = new org.apache.kafka.common.requests.InitProducerIdRequest.Builder(
            new org.apache.kafka.common.message.InitProducerIdRequestData()
                .setTransactionalId(null).setTransactionTimeoutMs(Integer.MAX_VALUE)).build((short) 1);
        String first = bootstrap.split(",")[0];
        var node = new Node(-1, first.substring(0, first.lastIndexOf(':')), Integer.parseInt(first.substring(first.lastIndexOf(':') + 1)));
        var resp = (org.apache.kafka.common.requests.InitProducerIdResponse) raw(node, req);
        System.out.println("error=" + resp.error().name());
        System.out.println("pid=" + resp.data().producerId());
        System.out.println("epoch=" + resp.data().producerEpoch());
    }

    // Values are "s-<sequence>", so a record written twice shows in count.
    static void seqSend(String topic, int partition, long pid, short epoch, int baseSeq, int count) throws Exception {
        var recs = new org.apache.kafka.common.record.SimpleRecord[count];
        for (int i = 0; i < count; i++) {
            int seq = baseSeq + i;
            recs[i] = new org.apache.kafka.common.record.SimpleRecord(System.currentTimeMillis(),
                ("k-" + seq).getBytes(), ("s-" + seq).getBytes());
        }
        var records = org.apache.kafka.common.record.MemoryRecords.withIdempotentRecords(
            org.apache.kafka.common.record.CompressionType.NONE, pid, epoch, baseSeq, recs);
        var data = new org.apache.kafka.common.message.ProduceRequestData().setAcks((short) -1).setTimeoutMs(30000);
        var tpd = new org.apache.kafka.common.message.ProduceRequestData.TopicProduceData().setName(topic)
            .setPartitionData(List.of(new org.apache.kafka.common.message.ProduceRequestData.PartitionProduceData()
                .setIndex(partition).setRecords(records)));
        var coll = new org.apache.kafka.common.message.ProduceRequestData.TopicProduceDataCollection();
        coll.add(tpd);
        data.setTopicData(coll);
        var req = new org.apache.kafka.common.requests.ProduceRequest.Builder((short) 8, (short) 8, data).build((short) 8);
        // Until a live leader answers, as a client retries: the metadata still
        // names a killed leader until the failover.
        long deadline = System.currentTimeMillis() + 60000;
        while (true) {
            org.apache.kafka.common.protocol.Errors err;
            try {
                var resp = (org.apache.kafka.common.requests.ProduceResponse) raw(leaderOf(topic, partition), req);
                err = org.apache.kafka.common.protocol.Errors.forCode(
                    resp.data().responses().iterator().next().partitionResponses().get(0).errorCode());
            } catch (java.io.IOException e) {
                err = org.apache.kafka.common.protocol.Errors.NETWORK_EXCEPTION;
            }
            boolean retriable = err == org.apache.kafka.common.protocol.Errors.NETWORK_EXCEPTION
                || err == org.apache.kafka.common.protocol.Errors.NOT_LEADER_OR_FOLLOWER
                || err == org.apache.kafka.common.protocol.Errors.LEADER_NOT_AVAILABLE;
            if (!retriable || System.currentTimeMillis() > deadline) {
                System.out.println("error=" + err.name());
                return;
            }
            Thread.sleep(500);
        }
    }

    // read_committed count of every partition: records, distinct values.
    // One transaction of `n` records keyed `<prefix><i>` on partition 0, then
    // commit, abort, or leave it open (the process exits without ending it).
    static void txn(String topic, String tid, int n, String prefix, String end, int timeoutMs) throws Exception {
        var p = producer(tid, timeoutMs);
        p.initTransactions();
        p.beginTransaction();
        for (int i = 0; i < n; i++) p.send(new ProducerRecord<>(topic, 0, prefix + i, prefix + i));
        p.flush();
        switch (end) {
            case "commit" -> p.commitTransaction();
            case "abort" -> p.abortTransaction();
            case "leave" -> { }
            default -> throw new IllegalArgumentException(end);
        }
        System.out.println("sent=" + n);
    }

    // What a consumer of partition 0 reads from the start, by the first
    // letter of the key, and where its reading ends (the last stable offset
    // for a committed read).
    static void read(String topic, boolean committedOnly) {
        var byPrefix = new TreeMap<String, Integer>();
        long end;
        try (var c = consumer(null, committedOnly)) {
            var tp = new TopicPartition(topic, 0);
            c.assign(List.of(tp));
            c.seekToBeginning(List.of(tp));
            end = c.endOffsets(List.of(tp)).get(tp);
            long deadline = System.currentTimeMillis() + 60000;
            while (System.currentTimeMillis() < deadline && c.position(tp) < end) {
                for (var r : c.poll(Duration.ofMillis(500))) byPrefix.merge(r.key().substring(0, 1), 1, Integer::sum);
            }
        }
        System.out.println("end=" + end);
        var line = new StringBuilder();
        byPrefix.forEach((k, v) -> line.append(k).append(v).append(' '));
        System.out.println("read=" + line.toString().trim());
    }

    static void count(String topic) {
        var values = new ArrayList<String>();
        try (var c = consumer(null, true)) {
            var tps = c.partitionsFor(topic).stream().map(i -> new TopicPartition(topic, i.partition())).toList();
            c.assign(tps);
            c.seekToBeginning(tps);
            var end = c.endOffsets(tps);
            long deadline = System.currentTimeMillis() + 120000;
            while (System.currentTimeMillis() < deadline && tps.stream().anyMatch(tp -> c.position(tp) < end.get(tp))) {
                for (var r : c.poll(Duration.ofMillis(500))) values.add(r.value());
            }
        }
        System.out.println("records=" + values.size());
        System.out.println("distinct=" + new HashSet<>(values).size());
    }
}
