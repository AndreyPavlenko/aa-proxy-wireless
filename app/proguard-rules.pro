# JNI upcalls from libaaproxy
-keep class me.aap.aaproxy.Overlay {
    public static boolean start(int, byte[], int, int, int, int, int, int, int, int);
    public static void input(java.nio.ByteBuffer, long, boolean);
    public static void stop();
    public static void screen(int, int, int, int, int, int, int);
    public static void nav(int, byte[]);
}
-keep class me.aap.aaproxy.PhoneMic {
    public static boolean start(int, int);
    public static int read(java.nio.ByteBuffer);
    public static void stop();
}

# Protobuf Lite finds message fields by name
-keepclassmembers class * extends com.google.protobuf.GeneratedMessageLite {
    <fields>;
}
