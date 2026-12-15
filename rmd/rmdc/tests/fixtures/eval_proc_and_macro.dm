/proc/LOG_VALUE()
	world.log << "proc"

/proc/print_proc()
	LOG_VALUE()

#define LOG_VALUE() world.log << "macro"

/proc/main()
	print_proc()
	LOG_VALUE()
