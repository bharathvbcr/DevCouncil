package rx

class TypeSpec {
    class Builder {
        fun note(text: String): Builder = this
    }

    companion object {
        fun builder(): Builder = Builder()
    }
}
