package dev.kiln.hello

@JvmInline
value class Px(val v: Long)

class Box<T>(val item: T) {
    fun <R> map(f: (T) -> R, label: String? = null): Box<R> = Box(f(item))
}

fun paint(text: String, size: Px = Px(1), tint: Px? = null, vararg tags: String): Unit {}

fun <T : Comparable<T>> List<T>.top(n: Int = 3): Map<String, List<T>> = emptyMap()

suspend fun load(block: suspend (Int) -> String?): Pair<Int, *>? = null

fun pick(a: Int): Int = a

fun pick(a: Long): Long = a
