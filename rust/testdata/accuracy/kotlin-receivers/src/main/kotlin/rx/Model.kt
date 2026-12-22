package rx

open class Node {
    fun ready(): Boolean = true
    val depth: Int = 1
}

class Leaf : Node()

/** Same member names as [Node] and [Recorder], unrelated. */
class Pane {
    fun ready(): Boolean = false
    val depth: Int = 2
    fun offer(v: Int): Int = v
    fun size(): Int = 0
}

class Recorder(val cap: Int) {
    fun offer(v: Int): Int = v + cap
}

enum class Signal { RED, GREEN }

enum class Lamp { RED, AMBER }

object Limits {
    const val CAP = 4
}

object Quotas {
    const val CAP = 9
}

class Holder(val CAP: Int)

fun <T> scoped(block: () -> T): T = block()

class Shelf {
    fun leaves(): List<Recorder> = emptyList()
}

class Dial {
    fun size(): Int = 1
    fun trim(): String = ""

    companion object {
        fun make(): Dial = Dial()
        fun pane(): Pane = Pane()
        fun label(): String = ""
    }

    val length: Int = 3
}
