/datum/probe/proc/empty_hook()

/datum/probe/child/proc/run()
	empty_hook()

/proc/main()
	var/datum/probe/child/probe = new
	probe.run()
	world.log << "PASS"
