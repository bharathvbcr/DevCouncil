package rx

class Uses {
    fun constant(): Signal = Signal.RED

    fun objectConst(): Int = Limits.CAP

    /** A parameter named like the object is a value, not the object. */
    fun shadowedConst(Limits: Holder): Int = Limits.CAP

    fun inherited(): Boolean {
        val leaf = Leaf()
        return leaf.ready()
    }

    fun lambdaLocal(): Int = scoped {
        val rec = Recorder(1)
        rec.offer(2)
    }

    fun lambdaAnnotated() {
        scoped {
            val rec: Recorder = Recorder(1)
            rec.offer(2)
        }
    }

    /** Two sibling lambdas give one name two types. */
    fun lambdaSiblings() {
        scoped { val it1 = Recorder(1); it1.offer(1) }
        scoped { val it1 = "text"; it1.length }
    }

    fun lambdaShadow(): Int {
        val rec = Recorder(1)
        return scoped {
            val rec = Pane()
            rec.offer(rec.size())
        }
    }

    fun nestedBuilder(): FileSpec.Builder = FileSpec.builder().note("a")

    fun loopElement(shelf: Shelf): Int {
        var total = 0
        for (rec in shelf.leaves()) total += rec.offer(1)
        return total
    }

    fun headOwn(): Int = Dial.make().size()

    fun headOther(): Int = Dial.pane().size()

    fun headExternal(): String = Dial.label().trim()
}
