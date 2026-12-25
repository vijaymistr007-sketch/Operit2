package app.operit

import android.os.Process
import java.io.File
import java.util.zip.ZipFile
import kotlin.system.exitProcess

/** Boots the shared Core library in an Android process owned by the privileged Host deployment. */
object ModuleMain {
    /** Keeps process startup independent of Activities, Flutter engines and application initialization. */
    @JvmStatic
    fun main(arguments: Array<String>) {
        try {
            check(Process.myUid() == 0) { "The privileged Android Host must run as Root" }
            require(arguments.size == 5) { "Expected deployment, data root, model, language and client UID" }
            val deployment = File(arguments[0]).canonicalFile
            check(deployment.isDirectory) { "Android Host deployment directory is missing" }
            val library = File(deployment, "system/app/Operit/lib/arm64/liboperit_flutter_bridge.so")
            check(library.isFile) { "Shared Android Host library is missing" }
            // The native host extracts the full image only on the first boot.
            val host = File(arguments[1], "users/0/host")
            if (File(host, "rootfs.sha256").isFile) {
                check(host.isAbsolute && host.canonicalFile == host) { "Invalid module host path: $host" }
                val expected = ZipFile(File(deployment, "system/app/Operit/Operit.apk")).use { apk ->
                    val entry = requireNotNull(apk.getEntry("assets/android-runtime/arm64-v8a/codex.sha256"))
                    apk.getInputStream(entry).bufferedReader().use { it.readText().trim() }
                }
                val busybox = File(library.parentFile, "liboperit_busybox.so")
                AndroidRuntimeAssets.ensureCodex(File(host, "rootfs"), busybox, expected) {
                    File(deployment, "runtime/assets/rootfs.tar.gz")
                }
            }
            System.load(library.absolutePath)
            runRuntime(deployment.path, arguments[1], arguments[2], arguments[3], arguments[4].toInt())
        } catch (error: Throwable) {
            System.err.println("Privileged Android Host failed: ${error.message}")
            error.printStackTrace(System.err)
            exitProcess(1)
        }
    }

    /** Runs the same Core implementation used by the application with privileged Host assembly. */
    @JvmStatic
    external fun runRuntime(deployment: String, dataRoot: String, model: String, language: String, clientUid: Int)
}
