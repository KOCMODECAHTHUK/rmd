#define OUTER() INNER()

/proc/main()
	OUTER()

#define INNER() world.log << "macro"
#undef INNER
